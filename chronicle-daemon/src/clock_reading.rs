//! Reads the clocks that cleanup's trusted present needs (ADR-032).

#![allow(
    clippy::disallowed_macros,
    reason = "at most one line per cleanup run, hourly checkpoint refresh or startup sweep"
)]

use chronicle_storage::ClockReading;

/// The wall clock, `CLOCK_MONOTONIC` and the boot session id. A part that
/// can't be read is `None`, which makes the reading count as a new boot.
pub(crate) fn read() -> ClockReading {
    let reading = ClockReading {
        wall_ms: chrono::Utc::now().timestamp_millis(),
        mono_ms: monotonic_ms(),
        boot: boot_session(),
    };
    let failed = match (reading.boot.is_none(), reading.mono_ms.is_none()) {
        (true, true) => Some("the boot session and the monotonic clock"),
        (true, false) => Some("the boot session"),
        (false, true) => Some("the monotonic clock"),
        (false, false) => None,
    };
    if let Some(failed) = failed {
        log::warn!("cleanup: could not read {failed}; treating this as a new boot");
    }
    reading
}

fn monotonic_ms() -> Option<i64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call's duration.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return None;
    }
    ms_from(ts.tv_sec, ts.tv_nsec)
}

fn ms_from(secs: i64, nanos: i64) -> Option<i64> {
    secs.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

pub(crate) fn boot_session() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: the name is NUL-terminated, `buf` is writable for `len` bytes,
    // and no new value is passed.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    boot_from_buffer(&buf[..len.min(buf.len())])
}

fn boot_from_buffer(buf: &[u8]) -> Option<String> {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let id = std::str::from_utf8(&buf[..end]).ok()?;
    (!id.is_empty()).then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sysctl_buffer_reads_up_to_its_nul() {
        assert_eq!(
            boot_from_buffer(b"BD081092-9556-4017-80DD-F486FF011A2A\0\0\0"),
            Some("BD081092-9556-4017-80DD-F486FF011A2A".to_owned())
        );
    }

    #[test]
    fn an_empty_buffer_is_no_boot_id() {
        assert_eq!(boot_from_buffer(b"\0"), None);
        assert_eq!(boot_from_buffer(b""), None);
    }

    #[test]
    fn a_buffer_with_no_nul_reads_whole_and_bad_utf8_is_no_boot_id() {
        assert_eq!(boot_from_buffer(b"ABC"), Some("ABC".to_owned()));
        assert_eq!(boot_from_buffer(&[0xff, 0xfe, 0]), None);
    }

    #[test]
    fn a_timespec_converts_to_whole_milliseconds() {
        assert_eq!(ms_from(12, 345_678_901), Some(12_345));
        assert_eq!(ms_from(i64::MAX, 0), None);
    }
}
