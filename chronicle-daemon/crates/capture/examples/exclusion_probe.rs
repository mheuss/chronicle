//! Spike probe for excluding apps from capture (CHR-287, Task 0).
//!
//! A snapshot from before the daemon's matching was settled. Its `owners`
//! maps a process to its outermost `.app` only. The daemon now matches any
//! bundle on the path (`exclusion::bundle_dirs`).
//!
//! Runs only in the test VM. Each subcommand prints one JSON line per result.
//!
//! ```text
//! exclusion_probe windows N
//! exclusion_probe windows-pair N
//! exclusion_probe owners
//! exclusion_probe delay N
//! exclusion_probe refresh N
//! exclusion_probe color BUNDLE_ID R G B
//! exclusion_probe audio BUNDLE_ID OUT_WAV start|mid|remove
//! exclusion_probe ids DIR...
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_char, c_int, c_void};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use core_foundation::array::CFArrayGetValueAtIndex;
use core_foundation::base::{CFType, TCFType};
use core_foundation::bundle::CFBundle;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation::url::CFURL;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements,
    kCGWindowListOptionOnScreenOnly,
};
use dispatch2::DispatchQueue;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMBlockBuffer, CMClock, CMSampleBuffer, CMSyncConvertTime, CMTime};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamOutput, SCStreamOutputType,
};

const USAGE: &str = "usage: exclusion_probe windows N | windows-pair N | owners | delay N | \
                     refresh N | color BUNDLE_ID R G B | audio BUNDLE_ID OUT_WAV start|mid|remove | \
                     ids DIR...";

// ---------------------------------------------------------------------------
// FFI
// ---------------------------------------------------------------------------

unsafe extern "C" {
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetImageBuffer(sbuf: *const c_void) -> *mut c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferGetWidth(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetBytesPerRow(pb: *mut c_void) -> usize;
    fn CVPixelBufferLockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: *mut c_void) -> *mut c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn opt_str(s: Option<&str>) -> String {
    s.map(json_str).unwrap_or_else(|| "null".into())
}

/// p50 and p95 of `values`, by nearest rank.
fn percentiles(values: &mut [f64]) -> (f64, f64) {
    if values.is_empty() {
        return (f64::NAN, f64::NAN);
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rank = |p: f64| {
        let i = ((p * values.len() as f64).ceil() as usize).clamp(1, values.len()) - 1;
        values[i]
    };
    (rank(0.50), rank(0.95))
}

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------

fn cmtime_ns(t: CMTime) -> Option<u64> {
    if !t.flags.contains(objc2_core_media::CMTimeFlags::Valid) || t.timescale <= 0 || t.value < 0 {
        return None;
    }
    Some((t.value as i128 * 1_000_000_000 / t.timescale as i128) as u64)
}

fn host_clock() -> CFRetained<CMClock> {
    unsafe { CMClock::host_time_clock() }
}

fn host_now_ns() -> u64 {
    cmtime_ns(unsafe { host_clock().time() }).unwrap_or(0)
}

/// The frame's presentation time in host-time nanoseconds, or `None` when the
/// stream has no clock or the time is invalid.
fn pts_host_ns(stream: &SCStream, sb: &CMSampleBuffer) -> Option<u64> {
    let clock = unsafe { stream.synchronizationClock() }?;
    let pts = unsafe { sb.presentation_time_stamp() };
    let host = host_clock();
    let converted = unsafe { CMSyncConvertTime(pts, &clock, &host) };
    cmtime_ns(converted)
}

// ---------------------------------------------------------------------------
// Windows and bundles
// ---------------------------------------------------------------------------

/// Owner pids of on-screen windows, plus the keys of the first window entry.
fn read_owners(want_keys: bool) -> Option<(Vec<i32>, Vec<String>)> {
    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let list = copy_window_info(options, kCGNullWindowID)?;
    let key_pid = CFString::new("kCGWindowOwnerPID");
    let mut pids = Vec::with_capacity(list.len() as usize);
    let mut keys = Vec::new();
    for i in 0..list.len() {
        let ptr = unsafe { CFArrayGetValueAtIndex(list.as_concrete_TypeRef(), i) };
        if ptr.is_null() {
            continue;
        }
        let dict: CFDictionary = unsafe { TCFType::wrap_under_get_rule(ptr as *const _) };
        if want_keys && i == 0 {
            let (ks, _) = dict.get_keys_and_values();
            for k in ks {
                let s: CFString = unsafe { TCFType::wrap_under_get_rule(k as *const _) };
                keys.push(s.to_string());
            }
            keys.sort();
        }
        if let Some(v) = dict.find(key_pid.as_concrete_TypeRef() as *const c_void) {
            let n: CFNumber = unsafe { TCFType::wrap_under_get_rule(*v as *const _) };
            if let Some(pid) = n.to_i32() {
                pids.push(pid);
            }
        }
    }
    Some((pids, keys))
}

fn executable_path(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; 4 * 1024];
    let n = unsafe { proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    String::from_utf8(buf).ok()
}

fn outermost_app(path: &str) -> Option<&str> {
    path.find(".app/").map(|i| &path[..i + 4])
}

fn bundle_id_at(app_path: &str) -> Option<String> {
    let url = CFURL::from_path(app_path, true)?;
    let bundle = CFBundle::new(url)?;
    let info = bundle.info_dictionary();
    let key = CFString::new("CFBundleIdentifier");
    let value: CFType = info.find(&key)?.clone();
    value.downcast::<CFString>().map(|s| s.to_string())
}

#[derive(Clone, Debug)]
enum BundleOf {
    NoApp,
    LookupFailed,
    App(String),
}

fn bundle_of(pid: i32) -> (Option<String>, BundleOf) {
    let Some(path) = executable_path(pid) else {
        return (None, BundleOf::LookupFailed);
    };
    let Some(app) = outermost_app(&path) else {
        return (Some(path), BundleOf::NoApp);
    };
    let app = app.to_string();
    match bundle_id_at(&app) {
        Some(id) => (Some(app), BundleOf::App(id)),
        None => (Some(app), BundleOf::LookupFailed),
    }
}

/// One window snapshot: the owner read plus a bundle mapping cached by pid.
/// It leaves out the per-owner start-time read the checker also makes.
/// Returns the time taken and the failed lookups.
fn snapshot(cache: &mut HashMap<i32, BundleOf>) -> Option<(f64, usize)> {
    let t0 = Instant::now();
    let (pids, _) = read_owners(false)?;
    let mut failed = 0;
    let mut seen = BTreeSet::new();
    for pid in pids {
        if !seen.insert(pid) {
            continue;
        }
        let b = cache.entry(pid).or_insert_with(|| bundle_of(pid).1);
        if matches!(b, BundleOf::LookupFailed) {
            failed += 1;
            cache.remove(&pid);
        }
    }
    Some((t0.elapsed().as_secs_f64() * 1e6, failed))
}

fn cmd_windows(n: usize) -> Result<(), String> {
    let (first, keys) = read_owners(true).ok_or("window list read failed")?;
    let mut cache = HashMap::new();
    let mut times = Vec::with_capacity(n);
    let mut raw = Vec::with_capacity(n);
    let mut read_failures = 0;
    let mut lookup_failures = 0;
    for _ in 0..n {
        let t0 = Instant::now();
        let ok = read_owners(false).is_some();
        raw.push(t0.elapsed().as_secs_f64() * 1e6);
        if !ok {
            read_failures += 1;
        }
        match snapshot(&mut cache) {
            Some((us, failed)) => {
                times.push(us);
                lookup_failures += failed;
            }
            None => read_failures += 1,
        }
    }
    let (p50, p95) = percentiles(&mut times);
    let (r50, r95) = percentiles(&mut raw);
    let distinct: BTreeSet<i32> = first.iter().copied().collect();
    println!(
        "{{\"cmd\":\"windows\",\"n\":{n},\"windows\":{},\"owners\":{},\"snapshot_p50_us\":{p50:.1},\
         \"snapshot_p95_us\":{p95:.1},\"read_only_p50_us\":{r50:.1},\"read_only_p95_us\":{r95:.1},\
         \"read_failures\":{read_failures},\"lookup_failures\":{lookup_failures},\"keys\":[{}]}}",
        first.len(),
        distinct.len(),
        keys.iter()
            .map(|k| json_str(k))
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok(())
}

fn cmd_windows_pair(n: usize) -> Result<(), String> {
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut cache = HashMap::new();
                let mut times = Vec::with_capacity(n);
                let mut failures = 0;
                for _ in 0..n {
                    barrier.wait();
                    match snapshot(&mut cache) {
                        Some((us, _)) => times.push(us),
                        None => failures += 1,
                    }
                }
                (times, failures)
            })
        })
        .collect();
    for (i, h) in handles.into_iter().enumerate() {
        let (mut times, failures) = h.join().map_err(|_| "thread panicked")?;
        let (p50, p95) = percentiles(&mut times);
        println!(
            "{{\"cmd\":\"windows-pair\",\"thread\":{i},\"n\":{n},\"snapshot_p50_us\":{p50:.1},\
             \"snapshot_p95_us\":{p95:.1},\"read_failures\":{failures}}}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ScreenCaptureKit helpers
// ---------------------------------------------------------------------------

struct Content {
    displays: Vec<Retained<SCDisplay>>,
    apps: Vec<Retained<SCRunningApplication>>,
}

fn shareable(timeout: Duration) -> Result<Content, String> {
    let (tx, rx) = sync_channel::<Result<Content, String>>(1);
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            if !error.is_null() {
                let _ = tx.send(Err(unsafe { (*error).localizedDescription() }.to_string()));
                return;
            }
            if content.is_null() {
                let _ = tx.send(Err("null content".into()));
                return;
            }
            let content = unsafe { &*content };
            let d = unsafe { content.displays() };
            let a = unsafe { content.applications() };
            let _ = tx.send(Ok(Content {
                displays: (0..d.len()).map(|i| d.objectAtIndex(i)).collect(),
                apps: (0..a.len()).map(|i| a.objectAtIndex(i)).collect(),
            }));
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    rx.recv_timeout(timeout)
        .map_err(|_| "shareable content timed out".to_string())?
}

fn wait_completion(rx: Receiver<Option<String>>, what: &str) -> Result<(), String> {
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(None) => Ok(()),
        Ok(Some(e)) => Err(format!("{what}: {e}")),
        Err(_) => Err(format!("{what}: timed out")),
    }
}

fn error_block(tx: std::sync::mpsc::SyncSender<Option<String>>) -> RcBlock<dyn Fn(*mut NSError)> {
    RcBlock::new(move |error: *mut NSError| {
        let msg = if error.is_null() {
            None
        } else {
            Some(unsafe { (*error).localizedDescription() }.to_string())
        };
        let _ = tx.send(msg);
    })
}

fn filter_excluding(
    display: &SCDisplay,
    apps: &[Retained<SCRunningApplication>],
) -> Retained<SCContentFilter> {
    let apps = NSArray::from_retained_slice(apps);
    let none = NSArray::new();
    unsafe {
        SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
            SCContentFilter::alloc(),
            display,
            &apps,
            &none,
        )
    }
}

/// Updates `stream`'s filter and returns the host time when SCK confirmed it.
fn update_filter(stream: &SCStream, filter: &SCContentFilter) -> Result<u64, String> {
    let (tx, rx) = sync_channel(1);
    let block = error_block(tx);
    unsafe { stream.updateContentFilter_completionHandler(filter, Some(&block)) };
    wait_completion(rx, "updateContentFilter")?;
    Ok(host_now_ns())
}

type Callback = Box<dyn Fn(&SCStream, &CMSampleBuffer, SCStreamOutputType) + Send + Sync>;

struct OutputIvars {
    callback: Callback,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = OutputIvars]
    struct ProbeOutput;

    unsafe impl NSObjectProtocol for ProbeOutput {}

    unsafe impl SCStreamOutput for ProbeOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn did_output(
            &self,
            stream: &SCStream,
            sb: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            (self.ivars().callback)(stream, sb, kind);
        }
    }
);

impl ProbeOutput {
    fn new(callback: Callback) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { callback });
        unsafe { msg_send![super(this), init] }
    }
}

struct Running {
    stream: Retained<SCStream>,
    _outputs: Vec<Retained<ProbeOutput>>,
    _queue: dispatch2::DispatchRetained<DispatchQueue>,
}

struct StreamSpec {
    audio: bool,
    width: usize,
    height: usize,
    interval: CMTime,
}

fn start_stream(
    filter: &SCContentFilter,
    spec: &StreamSpec,
    screen: Option<Callback>,
    audio: Option<Callback>,
) -> Result<Running, String> {
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(spec.width);
        config.setHeight(spec.height);
        config.setShowsCursor(false);
        config.setMinimumFrameInterval(spec.interval);
        config.setPixelFormat(u32::from_be_bytes(*b"BGRA"));
        if spec.audio {
            config.setCapturesAudio(true);
            config.setSampleRate(16_000);
            config.setChannelCount(1);
            config.setExcludesCurrentProcessAudio(true);
        }
    }
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), filter, &config, None)
    };
    let queue = DispatchQueue::new("dev.heuss.chronicle.exclusion-probe", None);
    let mut outputs = Vec::new();
    let screen = screen.unwrap_or_else(|| Box::new(|_, _, _| {}));
    let out = ProbeOutput::new(screen);
    unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*out),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| e.localizedDescription().to_string())?;
    }
    outputs.push(out);
    if let Some(audio) = audio {
        let out = ProbeOutput::new(audio);
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*out),
                    SCStreamOutputType::Audio,
                    Some(&queue),
                )
                .map_err(|e| e.localizedDescription().to_string())?;
        }
        outputs.push(out);
    }
    let (tx, rx) = sync_channel(1);
    let block = error_block(tx);
    unsafe { stream.startCaptureWithCompletionHandler(Some(&block)) };
    wait_completion(rx, "startCapture")?;
    Ok(Running {
        stream,
        _outputs: outputs,
        _queue: queue,
    })
}

fn stop_stream(r: &Running) {
    let (tx, rx) = sync_channel(1);
    let block = error_block(tx);
    unsafe { r.stream.stopCaptureWithCompletionHandler(Some(&block)) };
    let _ = wait_completion(rx, "stopCapture");
}

fn main_display(content: &Content) -> Result<Retained<SCDisplay>, String> {
    let main = unsafe { CGMainDisplayID() };
    content
        .displays
        .iter()
        .find(|d| unsafe { d.displayID() } == main)
        .or_else(|| content.displays.first())
        .cloned()
        .ok_or_else(|| "no displays".to_string())
}

fn apps_with_bundle(content: &Content, bundle_id: &str) -> Vec<Retained<SCRunningApplication>> {
    content
        .apps
        .iter()
        .filter(|a| unsafe { a.bundleIdentifier() }.to_string() == bundle_id)
        .cloned()
        .collect()
}

fn ms(ms: i64) -> CMTime {
    unsafe { CMTime::new(ms, 1000) }
}

fn has_image(sb: &CMSampleBuffer) -> bool {
    !unsafe { CMSampleBufferGetImageBuffer(sb as *const _ as *const c_void) }.is_null()
}

// ---------------------------------------------------------------------------
// Subcommands that need SCK
// ---------------------------------------------------------------------------

fn cmd_owners() -> Result<(), String> {
    let content = shareable(Duration::from_secs(10))?;
    let sck: BTreeMap<i32, String> = content
        .apps
        .iter()
        .map(|a| unsafe { (a.processID(), a.bundleIdentifier().to_string()) })
        .collect();
    let (pids, _) = read_owners(false).ok_or("window list read failed")?;
    let mut windows: BTreeMap<i32, usize> = BTreeMap::new();
    for pid in pids {
        *windows.entry(pid).or_default() += 1;
    }
    let mut failed = 0;
    for (pid, count) in &windows {
        let (path, b) = bundle_of(*pid);
        let (kind, id) = match &b {
            BundleOf::NoApp => ("no_app", None),
            BundleOf::LookupFailed => {
                failed += 1;
                ("lookup_failed", None)
            }
            BundleOf::App(id) => ("app", Some(id.as_str())),
        };
        println!(
            "{{\"cmd\":\"owners\",\"pid\":{pid},\"windows\":{count},\"path\":{},\"bundle_of\":{},\
             \"bundle_id\":{},\"sck_lists_pid\":{},\"sck_bundle_id\":{}}}",
            opt_str(path.as_deref()),
            json_str(kind),
            opt_str(id),
            sck.contains_key(pid),
            opt_str(sck.get(pid).map(String::as_str)),
        );
    }
    println!(
        "{{\"cmd\":\"owners\",\"summary\":true,\"owners\":{},\"lookup_failed\":{failed},\"sck_apps\":{}}}",
        windows.len(),
        sck.len()
    );
    Ok(())
}

fn cmd_delay(n: usize) -> Result<(), String> {
    let content = shareable(Duration::from_secs(10))?;
    let display = main_display(&content)?;
    let filter = filter_excluding(&display, &[]);
    let spec = StreamSpec {
        audio: false,
        width: unsafe { display.width() } as usize,
        height: unsafe { display.height() } as usize,
        interval: ms(33),
    };
    // (arrival - pts, window read done - pts), signed, in ms.
    let delays = Arc::new(Mutex::new(Vec::<(f64, f64)>::with_capacity(n)));
    let no_clock = Arc::new(AtomicU64::new(0));
    let clock_is_host = Arc::new(Mutex::new(None::<bool>));
    let (done_tx, done_rx) = sync_channel::<()>(1);
    let cb: Callback = {
        let delays = Arc::clone(&delays);
        let no_clock = Arc::clone(&no_clock);
        let clock_is_host = Arc::clone(&clock_is_host);
        Box::new(move |stream, sb, kind| {
            if kind != SCStreamOutputType::Screen || !has_image(sb) {
                return;
            }
            {
                let mut same = clock_is_host.lock().unwrap();
                if same.is_none() {
                    *same = Some(match unsafe { stream.synchronizationClock() } {
                        Some(c) => {
                            let host = host_clock();
                            let a: *const CMClock = &*c;
                            let b: *const CMClock = &*host;
                            a == b
                                || unsafe {
                                    core_foundation::base::CFEqual(a as *const _, b as *const _)
                                        != 0
                                }
                        }
                        None => false,
                    });
                }
            }
            let Some(pts) = pts_host_ns(stream, sb) else {
                no_clock.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let arrived = host_now_ns();
            let _ = read_owners(false);
            let read_at = host_now_ns();
            let signed = |t: u64| (t as i64 - pts as i64) as f64 / 1e6;
            let mut d = delays.lock().unwrap();
            if d.len() < n {
                d.push((signed(arrived), signed(read_at)));
                if d.len() == n {
                    let _ = done_tx.try_send(());
                }
            }
        })
    };
    let running = start_stream(&filter, &spec, Some(cb), None)?;
    let finished = done_rx.recv_timeout(Duration::from_secs(300)).is_ok();
    stop_stream(&running);
    let d = delays.lock().unwrap().clone();
    let got = d.len();
    let negative = d.iter().filter(|(_, r)| *r < 0.0).count();
    let mut arrive: Vec<f64> = d.iter().map(|(a, _)| *a).collect();
    let mut read: Vec<f64> = d.iter().map(|(_, r)| *r).collect();
    let (a50, a95) = percentiles(&mut arrive);
    let (p50, p95) = percentiles(&mut read);
    let (amin, min, max) = (
        arrive.first().copied().unwrap_or(f64::NAN),
        read.first().copied().unwrap_or(f64::NAN),
        read.last().copied().unwrap_or(f64::NAN),
    );
    println!(
        "{{\"cmd\":\"delay\",\"n\":{n},\"frames\":{got},\"finished\":{finished},\
         \"arrive_min_ms\":{amin:.3},\"arrive_p50_ms\":{a50:.3},\"arrive_p95_ms\":{a95:.3},\
         \"read_min_ms\":{min:.3},\"read_p50_ms\":{p50:.3},\"read_p95_ms\":{p95:.3},\"read_max_ms\":{max:.3},\
         \"reads_before_pts\":{negative},\"frames_without_clock\":{},\"clock_is_host\":{}}}",
        no_clock.load(Ordering::Relaxed),
        clock_is_host
            .lock()
            .unwrap()
            .map(|b| b.to_string())
            .unwrap_or_else(|| "null".into())
    );
    Ok(())
}

fn cmd_refresh(n: usize) -> Result<(), String> {
    let content = shareable(Duration::from_secs(10))?;
    let mut running = Vec::new();
    for d in &content.displays {
        let filter = filter_excluding(d, &[]);
        let spec = StreamSpec {
            audio: false,
            width: unsafe { d.width() } as usize,
            height: unsafe { d.height() } as usize,
            interval: ms(1000),
        };
        running.push((d.clone(), start_stream(&filter, &spec, None, None)?));
    }
    let mut total = Vec::with_capacity(n);
    let mut lookup = Vec::with_capacity(n);
    let mut errors = 0;
    for i in 0..n {
        let t0 = Instant::now();
        let fresh = match shareable(Duration::from_secs(2)) {
            Ok(c) => c,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        lookup.push(t0.elapsed().as_secs_f64() * 1e3);
        // Alternate between two sets so every update is a real change.
        let set: Vec<_> = if i % 2 == 0 {
            fresh.apps.iter().take(1).cloned().collect()
        } else {
            Vec::new()
        };
        for (d, r) in &running {
            let filter = autoreleasepool(|_| filter_excluding(d, &set));
            if update_filter(&r.stream, &filter).is_err() {
                errors += 1;
            }
        }
        total.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    for (_, r) in &running {
        stop_stream(r);
    }
    let (p50, p95) = percentiles(&mut total);
    let (l50, l95) = percentiles(&mut lookup);
    println!(
        "{{\"cmd\":\"refresh\",\"n\":{n},\"streams\":{},\"p50_ms\":{p50:.2},\"p95_ms\":{p95:.2},\
         \"lookup_p50_ms\":{l50:.2},\"lookup_p95_ms\":{l95:.2},\"errors\":{errors}}}",
        running.len()
    );
    Ok(())
}

/// Counts BGRA pixels within 4 of `rgb` in an image frame.
fn count_color(sb: &CMSampleBuffer, rgb: [u8; 3]) -> Option<u64> {
    let pb = unsafe { CMSampleBufferGetImageBuffer(sb as *const _ as *const c_void) };
    if pb.is_null() {
        return None;
    }
    unsafe {
        if CVPixelBufferLockBaseAddress(pb, 1) != 0 {
            return None;
        }
        let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
        let w = CVPixelBufferGetWidth(pb);
        let h = CVPixelBufferGetHeight(pb);
        let row = CVPixelBufferGetBytesPerRow(pb);
        let mut hits = 0u64;
        if !base.is_null() {
            let data = std::slice::from_raw_parts(base, row * h);
            for y in 0..h {
                let line = &data[y * row..y * row + w * 4];
                for [b, g, r, _] in line.as_chunks::<4>().0 {
                    let (b, g, r) = (*b, *g, *r);
                    if r.abs_diff(rgb[0]) <= 4 && g.abs_diff(rgb[1]) <= 4 && b.abs_diff(rgb[2]) <= 4
                    {
                        hits += 1;
                    }
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(pb, 1);
        Some(hits)
    }
}

/// One image frame seen by `color`: presentation and arrival in host ns, and
/// the count of matching pixels.
struct ColorFrame {
    pts: Option<u64>,
    arrived: u64,
    hits: u64,
}

/// Updates `stream`'s filter and returns the host times when the update was
/// sent and when its completion handler ran.
fn update_filter_stamped(
    stream: &SCStream,
    filter: &SCContentFilter,
) -> Result<(u64, u64), String> {
    let (tx, rx) = sync_channel::<(u64, Option<String>)>(1);
    let block = RcBlock::new(move |error: *mut NSError| {
        let at = host_now_ns();
        let msg = if error.is_null() {
            None
        } else {
            Some(unsafe { (*error).localizedDescription() }.to_string())
        };
        let _ = tx.send((at, msg));
    });
    let sent = host_now_ns();
    unsafe { stream.updateContentFilter_completionHandler(filter, Some(&block)) };
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok((at, None)) => Ok((sent, at)),
        Ok((_, Some(e))) => Err(format!("updateContentFilter: {e}")),
        Err(_) => Err("updateContentFilter: timed out".into()),
    }
}

fn rel_ms(t: u64, origin: u64) -> f64 {
    (t as i64 - origin as i64) as f64 / 1e6
}

fn cmd_color(bundle_id: &str, rgb: [u8; 3]) -> Result<(), String> {
    let content = shareable(Duration::from_secs(10))?;
    let display = main_display(&content)?;
    if apps_with_bundle(&content, bundle_id).is_empty() {
        return Err("app not listed by SCK; is it running with a window?".into());
    }
    let filter = filter_excluding(&display, &[]);
    let spec = StreamSpec {
        audio: false,
        width: unsafe { display.width() } as usize,
        height: unsafe { display.height() } as usize,
        interval: ms(33),
    };
    let frames = Arc::new(Mutex::new(Vec::<ColorFrame>::new()));
    let cb: Callback = {
        let frames = Arc::clone(&frames);
        Box::new(move |stream, sb, kind| {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            let arrived = host_now_ns();
            let pts = pts_host_ns(stream, sb);
            let Some(hits) = count_color(sb, rgb) else {
                return;
            };
            frames
                .lock()
                .unwrap()
                .push(ColorFrame { pts, arrived, hits });
        })
    };
    let running = start_stream(&filter, &spec, Some(cb), None)?;
    std::thread::sleep(Duration::from_secs(5));
    let fresh = shareable(Duration::from_secs(5))?;
    let target = apps_with_bundle(&fresh, bundle_id);
    let excluded = filter_excluding(&display, &target);
    let (sent, done) = update_filter_stamped(&running.stream, &excluded)?;
    std::thread::sleep(Duration::from_secs(10));
    stop_stream(&running);
    let frames = frames.lock().unwrap();

    let dated: Vec<(u64, &ColorFrame)> = frames
        .iter()
        .filter_map(|f| f.pts.map(|p| (p, f)))
        .collect();
    let mut gaps: Vec<f64> = dated.windows(2).map(|w| rel_ms(w[1].0, w[0].0)).collect();
    let (gap50, _) = percentiles(&mut gaps);
    let (mut bf, mut bh, mut af, mut ah, mut apx) = (0, 0, 0, 0, 0);
    let mut after_index = 0;
    for (pts, f) in &dated {
        let after = *pts > done;
        if after {
            after_index += 1;
            af += 1;
            if f.hits > 0 {
                ah += 1;
                apx += f.hits;
            }
        } else {
            bf += 1;
            if f.hits > 0 {
                bh += 1;
            }
        }
        // Frames near the update, and every hit after it.
        let near = rel_ms(*pts, done).abs() <= 150.0 || rel_ms(f.arrived, done).abs() <= 150.0;
        if near || (after && f.hits > 0) {
            println!(
                "{{\"cmd\":\"color-frame\",\"pts_ms\":{:.3},\"arrive_ms\":{:.3},\"after\":{after},\
                 \"after_index\":{},\"hit\":{},\"hit_pixels\":{}}}",
                rel_ms(*pts, done),
                rel_ms(f.arrived, done),
                if after { after_index } else { 0 },
                f.hits > 0,
                f.hits
            );
        }
    }
    println!(
        "{{\"cmd\":\"color\",\"rgb\":[{},{},{}],\"processes\":{},\"interval_ms\":33,\
         \"pts_gap_p50_ms\":{gap50:.3},\"sent_to_done_ms\":{:.3},\"before_frames\":{bf},\
         \"before_hit_frames\":{bh},\"after_frames\":{af},\"after_hit_frames\":{ah},\
         \"after_hit_pixels\":{apx},\"undated_frames\":{}}}",
        rgb[0],
        rgb[1],
        rgb[2],
        target.len(),
        rel_ms(done, sent),
        frames.len() - dated.len()
    );
    Ok(())
}

fn pcm_samples(sb: &CMSampleBuffer) -> Option<Vec<f32>> {
    let block: CFRetained<CMBlockBuffer> = unsafe { sb.data_buffer() }?;
    let len = unsafe { block.data_length() };
    if len == 0 {
        return None;
    }
    let mut ptr: *mut c_char = std::ptr::null_mut();
    let mut at_offset = 0usize;
    let status = unsafe { block.data_pointer(0, &mut at_offset, std::ptr::null_mut(), &mut ptr) };
    if status != 0 || ptr.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, at_offset) };
    Some(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect(),
    )
}

fn write_wav(path: &Path, samples: &[f32]) -> Result<(), String> {
    let data_len = (samples.len() * 4) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&(16_000u32 * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, out).map_err(|e| e.to_string())
}

fn rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
}

fn cmd_audio(bundle_id: &str, out: &Path, mode: &str) -> Result<(), String> {
    if !matches!(mode, "start" | "mid" | "remove") {
        return Err(format!("unknown mode {mode}\n{USAGE}"));
    }
    let content = shareable(Duration::from_secs(10))?;
    let display = main_display(&content)?;
    let target = apps_with_bundle(&content, bundle_id);
    if target.is_empty() {
        return Err("app not listed by SCK; is it running with a window?".into());
    }
    let initial = if mode == "mid" {
        Vec::new()
    } else {
        target.clone()
    };
    let filter = filter_excluding(&display, &initial);
    let spec = StreamSpec {
        audio: true,
        width: 320,
        height: 200,
        interval: ms(1000),
    };
    // Each buffer with its host time, so the take can be split at the update.
    let buffers = Arc::new(Mutex::new(Vec::<(Option<u64>, Vec<f32>)>::new()));
    let audio_cb: Callback = {
        let buffers = Arc::clone(&buffers);
        Box::new(move |stream, sb, kind| {
            if kind != SCStreamOutputType::Audio {
                return;
            }
            if let Some(samples) = pcm_samples(sb) {
                buffers
                    .lock()
                    .unwrap()
                    .push((pts_host_ns(stream, sb), samples));
            }
        })
    };
    let started = Instant::now();
    let running = start_stream(&filter, &spec, None, Some(audio_cb))?;
    let mut update_at = None;
    let change_after = match mode {
        "mid" => Some((Duration::from_secs(5), target.clone())),
        "remove" => Some((Duration::from_secs(10), Vec::new())),
        _ => None,
    };
    if let Some((after, set)) = change_after {
        std::thread::sleep(after.saturating_sub(started.elapsed()));
        let f = filter_excluding(&display, &set);
        update_at = Some(update_filter(&running.stream, &f)?);
    }
    std::thread::sleep(Duration::from_secs(20).saturating_sub(started.elapsed()));
    stop_stream(&running);
    let buffers = buffers.lock().unwrap();
    let all: Vec<f32> = buffers
        .iter()
        .flat_map(|(_, s)| s.iter().copied())
        .collect();
    write_wav(out, &all)?;
    let mut extra = String::new();
    if let Some(at) = update_at {
        let pre: Vec<f32> = buffers
            .iter()
            .filter(|(t, _)| t.is_some_and(|t| t <= at))
            .flat_map(|(_, s)| s.iter().copied())
            .collect();
        let post: Vec<f32> = buffers
            .iter()
            .filter(|(t, _)| t.is_some_and(|t| t > at))
            .flat_map(|(_, s)| s.iter().copied())
            .collect();
        let pre_path = out.with_extension("pre.wav");
        let post_path = out.with_extension("post.wav");
        write_wav(&pre_path, &pre)?;
        write_wav(&post_path, &post)?;
        extra = format!(
            ",\"pre_samples\":{},\"pre_rms\":{:.6},\"post_samples\":{},\"post_rms\":{:.6}",
            pre.len(),
            rms(&pre),
            post.len(),
            rms(&post)
        );
    }
    let undated = buffers.iter().filter(|(t, _)| t.is_none()).count();
    println!(
        "{{\"cmd\":\"audio\",\"mode\":{},\"processes\":{},\"buffers\":{},\"undated_buffers\":{undated},\
         \"samples\":{},\"rms\":{:.6}{extra}}}",
        json_str(mode),
        target.len(),
        buffers.len(),
        all.len(),
        rms(&all)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// ids
// ---------------------------------------------------------------------------

fn id_fits(id: &str) -> bool {
    (1..=255).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn walk_apps(dir: &Path, depth: usize, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        if p.extension().is_some_and(|x| x == "app") {
            out.push(p);
        } else if depth < 3 {
            walk_apps(&p, depth + 1, out);
        }
    }
}

fn cmd_ids(dirs: &[String]) -> Result<(), String> {
    let mut apps = Vec::new();
    for d in dirs {
        walk_apps(Path::new(d), 0, &mut apps);
    }
    apps.sort();
    let (mut total, mut misfits, mut missing) = (0, 0, 0);
    for app in &apps {
        let path = app.to_string_lossy();
        let id = bundle_id_at(&path);
        total += 1;
        let fits = id.as_deref().map(id_fits);
        match fits {
            Some(false) => misfits += 1,
            None => missing += 1,
            _ => {}
        }
        println!(
            "{{\"cmd\":\"ids\",\"app\":{},\"bundle_id\":{},\"fits\":{}}}",
            json_str(&path),
            opt_str(id.as_deref()),
            fits.map(|b| b.to_string()).unwrap_or_else(|| "null".into())
        );
    }
    println!(
        "{{\"cmd\":\"ids\",\"summary\":true,\"apps\":{total},\"misfits\":{misfits},\"no_id\":{missing}}}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn count(arg: Option<&String>) -> Result<usize, String> {
    arg.ok_or(USAGE)?
        .parse()
        .map_err(|_| format!("N must be a number\n{USAGE}"))
}

fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("windows") => cmd_windows(count(args.get(1))?),
        Some("windows-pair") => cmd_windows_pair(count(args.get(1))?),
        Some("owners") => cmd_owners(),
        Some("delay") => cmd_delay(count(args.get(1))?),
        Some("refresh") => cmd_refresh(count(args.get(1))?),
        Some("color") => {
            let [_, id, r, g, b] = args else {
                return Err(USAGE.into());
            };
            let c = |s: &String| s.parse::<u8>().map_err(|_| "R G B are 0-255".to_string());
            cmd_color(id, [c(r)?, c(g)?, c(b)?])
        }
        Some("audio") => {
            let [_, id, out, mode] = args else {
                return Err(USAGE.into());
            };
            cmd_audio(id, Path::new(out), mode)
        }
        Some("ids") if args.len() > 1 => cmd_ids(&args[1..]),
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("exclusion_probe: {e}");
            ExitCode::FAILURE
        }
    }
}
