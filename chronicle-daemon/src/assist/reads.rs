//! The two reads an assistant asks for on `assist.sock`.

use chronicle_ipc::SearchFilter;
use chronicle_ipc::assist::{ReadTextRequest, SearchRequest};
use chronicle_storage::{AssistSearch, AssistText};

use super::layer::{AssistRead, ReadError, ReadOutput, ScopedStore};

/// `search`, as the assistant sent it.
pub struct SearchRead(SearchRequest);

impl SearchRead {
    pub fn new(request: SearchRequest) -> Self {
        Self(request)
    }
}

impl AssistRead for SearchRead {
    fn tool(&self) -> &'static str {
        "search"
    }

    fn query_for_log(&self) -> Option<&str> {
        Some(self.0.query.as_str())
    }

    fn wanted(&self) -> SearchFilter {
        self.0.filter
    }

    fn run(&self, store: &ScopedStore) -> Result<ReadOutput, ReadError> {
        let request = &self.0;
        store.search(&AssistSearch {
            query: request.query.as_str(),
            from_ms: request.from_ms,
            to_ms: request.to_ms,
            filter: request.filter,
            limit: request.limit,
            offset: request.offset,
        })
    }
}

/// `read_text`, as the assistant sent it.
pub struct TextRead(ReadTextRequest);

impl TextRead {
    pub fn new(request: ReadTextRequest) -> Self {
        Self(request)
    }
}

impl AssistRead for TextRead {
    fn tool(&self) -> &'static str {
        "read_text"
    }

    fn query_for_log(&self) -> Option<&str> {
        None
    }

    fn wanted(&self) -> SearchFilter {
        self.0.filter
    }

    fn run(&self, store: &ScopedStore) -> Result<ReadOutput, ReadError> {
        let request = &self.0;
        store.read_text(&AssistText {
            from_ms: request.from_ms,
            to_ms: request.to_ms,
            at_ms: request.at_ms,
            filter: request.filter,
        })
    }
}

#[cfg(test)]
mod tests {
    use chronicle_ipc::ReadQuery;

    use super::*;

    #[test]
    fn each_read_names_its_tool_query_and_sources() {
        let search = SearchRead::new(SearchRequest {
            query: ReadQuery::new("kettle"),
            from_ms: 1,
            to_ms: 2,
            filter: SearchFilter::AudioOnly,
            limit: 20,
            offset: 0,
            max_tokens: None,
        });
        assert_eq!(search.tool(), "search");
        assert_eq!(search.query_for_log(), Some("kettle"));
        assert_eq!(search.wanted(), SearchFilter::AudioOnly);
        let text = TextRead::new(ReadTextRequest {
            from_ms: 1,
            to_ms: 3,
            at_ms: 2,
            filter: SearchFilter::ScreenOnly,
            max_tokens: None,
        });
        assert_eq!(text.tool(), "read_text");
        assert_eq!(text.query_for_log(), None);
        assert_eq!(text.wanted(), SearchFilter::ScreenOnly);
    }
}
