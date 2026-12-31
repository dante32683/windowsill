//! Record the protocol call below both Switch and Native. The live tests still use the real pipe.
use super::{Backend, ClientError, FileIndex, Order, Switch, protocol};
use crate::search::parse_search;
use std::time::Duration;

// SEARCH has no skip. SEARCH_FROM has one even on its first page.
type Call = (Option<u64>, u32, protocol::Order);

pub(super) struct Client {
    pipe: protocol::Client,
    calls: Option<Vec<Call>>,
}

impl Client {
    pub(super) fn new(name: &str) -> Self {
        Self {
            pipe: protocol::Client::new(name),
            calls: None,
        }
    }

    pub(super) fn status(&mut self, timeout: Duration) -> Result<String, ClientError> {
        self.pipe.status(timeout)
    }

    pub(super) fn search(
        &mut self,
        request: &protocol::Search,
        timeout: Duration,
    ) -> Result<protocol::Results, ClientError> {
        if let Some(calls) = &mut self.calls {
            calls.push((None, request.cap, request.order));
            return Ok(empty());
        }
        self.pipe.search(request, timeout)
    }

    pub(super) fn search_from(
        &mut self,
        page: &protocol::PagedSearch,
        timeout: Duration,
    ) -> Result<protocol::Results, ClientError> {
        if let Some(calls) = &mut self.calls {
            calls.push((Some(page.skip), page.search.cap, page.search.order));
            return Ok(empty());
        }
        self.pipe.search_from(page, timeout)
    }
}

fn empty() -> protocol::Results {
    protocol::Results {
        state: protocol::State::Ready,
        more: false,
        total: 0,
        lag_ms: 0,
        rows: vec![],
    }
}

#[test]
fn only_paged_reads_send_search_from_even_at_zero() {
    let search = parse_search("report");
    for backend in [Backend::Native, Backend::Trial] {
        let mut switch = Switch::new(backend);
        switch.native.client.get_mut().unwrap().calls = Some(vec![]);
        switch.search(&search, 7, Order::Name).unwrap();
        for skip in [0, 11] {
            switch
                .search_from(&search, skip, 11, Order::RecentFirst)
                .unwrap();
        }
        let calls = switch.native.client.into_inner().unwrap().calls.unwrap();
        assert_eq!(
            calls,
            [
                (None, 7, protocol::Order::Name),
                (Some(0), 11, protocol::Order::RecentFirst),
                (Some(11), 11, protocol::Order::RecentFirst),
            ]
        );
    }
}
