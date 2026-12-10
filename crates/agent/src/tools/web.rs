//! `web_search` and `fetch_url`, over the web module.
//!
//! A fetch stays on the public internet until the approval matrix lets it
//! leave: a loopback, private or link-local address is where a model can
//! reach what only this machine or this network can. The web module names
//! such a host before it sends anything there, the user is asked about that
//! host, and the fetch is made again with it allowed. A redirect to another
//! such host is asked about in its turn.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::{Call, Flow, Reply, Tools, capped, parse};
use crate::approval::{Action, ApprovalRequest, FetchRequest, Gate, gate};
use crate::ports::{PrivateTargets, Web, WebFailure};

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
}

#[derive(Deserialize)]
struct FetchArgs {
    url: String,
}

impl Tools {
    pub(super) async fn web_search(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        let web = self.web("web_search")?;
        let args: SearchArgs = parse(arguments)?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(Reply::error("search query cannot be empty"));
        }
        let results = call
            .unless_cancelled(web.search(query, call.cancel))
            .await?
            .map_err(failure)?;
        Ok(Reply::ok(capped(results)))
    }

    pub(super) async fn fetch_url(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        let web = self.web("fetch_url")?;
        let args: FetchArgs = parse(arguments)?;
        let url = args.url.trim();
        if url.is_empty() {
            return Err(Reply::error("URL cannot be empty"));
        }
        let mut private = match gate(call.mode, Action::PrivateFetch) {
            Gate::Run => PrivateTargets::Any,
            Gate::Ask | Gate::Refuse => PrivateTargets::Hosts(Vec::new()),
        };
        let page = loop {
            let fetched = call
                .unless_cancelled(web.fetch(url, &private, call.cancel))
                .await?;
            match (fetched, &mut private) {
                // A host named again after it was allowed is not asked
                // about a second time: that would go on for ever.
                (Err(WebFailure::PrivateTarget { host }), PrivateTargets::Hosts(approved))
                    if !approved.contains(&host) =>
                {
                    let notice = format!(
                        "URL not fetched: {host} is a loopback, private or link-local address, \
                         which plan mode does not reach."
                    );
                    self.permit(
                        call,
                        Action::PrivateFetch,
                        &notice,
                        "Fetch rejected by user.",
                        || {
                            ApprovalRequest::PrivateFetch(FetchRequest {
                                url: url.to_owned(),
                                host: host.clone(),
                            })
                        },
                    )
                    .await?;
                    approved.push(host);
                }
                (fetched, _) => break fetched.map_err(failure)?,
            }
        };
        Ok(Reply::ok(capped(page)))
    }

    fn web(&self, tool: &str) -> Result<Arc<dyn Web>, Reply> {
        self.web
            .clone()
            .ok_or_else(|| Reply::error(format!("{tool} is not available in this session")))
    }
}

fn failure(failure: WebFailure) -> Reply {
    match failure {
        WebFailure::Cancelled => Reply::cancelled(),
        WebFailure::Failed(message) => Reply::error(message),
        WebFailure::PrivateTarget { host } => Reply::error(format!(
            "{host} is a loopback, private or link-local address"
        )),
    }
}
