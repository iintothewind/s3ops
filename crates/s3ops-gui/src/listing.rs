//! Paged listing state for one bucket prefix (FIL-7, NFR-8).

use std::collections::VecDeque;

use s3ops_core::events::{Command, ReqId};
use s3ops_core::storage::Page;

/// Pages kept in memory per prefix; older ones are re-fetched from their stored token.
pub const MAX_CACHED_PAGES: usize = 20;

pub struct PagedListing {
    pub bucket: String,
    pub prefix: String,
    page_size: u32,
    /// `tokens[i]` starts page `i`; `tokens[0]` is `None`. A token for page `i + 1` exists once
    /// page `i` has loaded and was truncated.
    tokens: Vec<Option<String>>,
    /// Least recently used first.
    cache: VecDeque<(usize, Page)>,
    current: usize,
    loading: Option<ReqId>,
    error: Option<String>,
}

impl PagedListing {
    pub fn new(bucket: String, prefix: String, page_size: u32) -> Self {
        Self {
            bucket,
            prefix,
            page_size,
            tokens: vec![None],
            cache: VecDeque::new(),
            current: 0,
            loading: None,
            error: None,
        }
    }

    /// Shows page `index`; returns the request to send when it is not cached. Unknown pages
    /// (beyond the last known token) are ignored.
    pub fn goto(&mut self, index: usize, req_id: ReqId) -> Option<Command> {
        if index >= self.tokens.len() {
            return None;
        }
        self.current = index;
        self.error = None;
        if let Some(pos) = self.cache.iter().position(|(i, _)| *i == index) {
            let entry = self.cache.remove(pos).expect("position is in range");
            self.cache.push_back(entry);
            self.loading = None;
            return None;
        }
        self.loading = Some(req_id);
        Some(Command::ListPage {
            req_id,
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            start_token: self.tokens[index].clone(),
            page_size: self.page_size,
        })
    }

    /// Drops cached pages and re-fetches the current one; later tokens may have shifted.
    pub fn refresh(&mut self, req_id: ReqId) -> Option<Command> {
        self.cache.clear();
        self.tokens.truncate(self.current + 1);
        self.goto(self.current, req_id)
    }

    /// Applies a response; returns false when it belongs to an older request.
    pub fn on_page(&mut self, req_id: ReqId, result: Result<Page, String>) -> bool {
        if self.loading != Some(req_id) {
            return false;
        }
        self.loading = None;
        match result {
            Ok(page) => {
                if let Some(next) = &page.next_token
                    && self.tokens.len() == self.current + 1
                {
                    self.tokens.push(Some(next.clone()));
                }
                self.cache.retain(|(i, _)| *i != self.current);
                self.cache.push_back((self.current, page));
                while self.cache.len() > MAX_CACHED_PAGES {
                    self.cache.pop_front();
                }
            }
            Err(e) => self.error = Some(e),
        }
        true
    }

    pub fn page(&self) -> Option<&Page> {
        self.cache.iter().find(|(i, _)| *i == self.current).map(|(_, p)| p)
    }

    pub fn current(&self) -> usize {
        self.current
    }

    pub fn loading(&self) -> Option<ReqId> {
        self.loading
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn has_prev(&self) -> bool {
        self.current > 0
    }

    pub fn has_next(&self) -> bool {
        self.tokens.len() > self.current + 1
    }

    /// 1-based item range of the current page; every page before the last one is full.
    pub fn item_range(&self) -> Option<(usize, usize)> {
        let page = self.page().filter(|p| !p.is_empty())?;
        let first = self.current * self.page_size as usize + 1;
        Some((first, first + page.len() - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(tag: usize, next: Option<&str>) -> Page {
        Page {
            folders: vec![format!("p{tag}/")],
            objects: vec![],
            next_token: next.map(str::to_owned),
        }
    }

    fn start_token(cmd: Option<Command>) -> Option<Option<String>> {
        match cmd? {
            Command::ListPage { start_token, .. } => Some(start_token),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn next_prev_use_tokens_and_cache() {
        let mut l = PagedListing::new("b".into(), "".into(), 1);
        assert_eq!(start_token(l.goto(0, 1)), Some(None));
        assert!(l.on_page(1, Ok(page(0, Some("t1")))));
        assert!(l.has_next() && !l.has_prev());

        assert_eq!(start_token(l.goto(1, 2)), Some(Some("t1".into())));
        assert!(l.on_page(2, Ok(page(1, None))));
        assert!(!l.has_next());
        assert_eq!(l.item_range(), Some((2, 2)));

        // Prev is served from the cache.
        assert!(l.goto(0, 3).is_none());
        assert_eq!(l.page().unwrap().folders, ["p0/"]);
        assert_eq!(l.loading(), None);

        // Unknown pages are ignored.
        assert!(l.goto(5, 4).is_none());
        assert_eq!(l.current(), 0);
    }

    #[test]
    fn stale_responses_are_dropped() {
        let mut l = PagedListing::new("b".into(), "".into(), 1);
        l.goto(0, 1);
        l.refresh(2);
        assert!(!l.on_page(1, Ok(page(0, None))));
        assert!(l.page().is_none());
        assert!(l.on_page(2, Err("denied".into())));
        assert_eq!(l.error(), Some("denied"));
    }

    #[test]
    fn evicted_pages_are_refetched_with_their_token() {
        let mut l = PagedListing::new("b".into(), "".into(), 1);
        let n = MAX_CACHED_PAGES + 2;
        for i in 0..n {
            let req = i as ReqId;
            assert!(l.goto(i, req).is_some());
            let token = format!("t{}", i + 1);
            l.on_page(req, Ok(page(i, Some(&token))));
        }
        assert_eq!(l.cache.len(), MAX_CACHED_PAGES);
        assert_eq!(start_token(l.goto(1, 100)), Some(Some("t1".into())));
        assert!(l.goto(n - 1, 101).is_none(), "recent page still cached");
    }
}
