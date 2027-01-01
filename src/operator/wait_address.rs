//! One request a `wait:` step makes to see whether an address is ready yet.

use std::time::Duration;

use crate::error::Result;

/// What an address answered: its status, how long it asked to be left alone, and its body
/// when that was asked for.
#[cfg_attr(not(feature = "http-fetch"), allow(dead_code))]
pub(crate) struct AddressAnswer {
    pub(crate) status: u16,
    pub(crate) retry_after: Option<Duration>,
    pub(crate) body: Vec<u8>,
}

/// The most of an answer's body a wait reads. A longer one is cut, and so is not JSON.
#[cfg(feature = "http-fetch")]
const BODY_BYTES: u64 = 16 * 1024 * 1024;

/// Ask `url` with a GET that takes `limit` at most, sending `headers_env` with each value
/// read through `secret`, and keep the body when `want_body` is set. A redirect is followed
/// without those headers, as `http_fetch` follows one. The inner `Err` says why no answer
/// came; the outer one is a wait that can never ask.
#[cfg(feature = "http-fetch")]
pub(crate) fn ask_address(
    step: &str,
    url: &str,
    headers_env: &indexmap::IndexMap<String, serde_yaml::Value>,
    secret: impl Fn(&str) -> Option<String>,
    limit: Duration,
    want_body: bool,
) -> Result<std::result::Result<AddressAnswer, String>> {
    use super::http_fetch::{Deadline, MAX_REDIRECTS, join_location, request_headers, retry_after};
    use std::io::Read;

    let secret_headers = super::headers_env::resolve_wait_headers_env(headers_env, secret)
        .map_err(|why| crate::error::Error::BlockFailed {
            step: step.to_string(),
            reason: format!("step '{step}': {why}"),
        })?;
    let deadline = Deadline::after(Some(limit));
    let none = std::collections::BTreeMap::new();
    let mut at = url.to_string();
    for hop in 0..=MAX_REDIRECTS {
        let mut request = deadline.request("GET", &at);
        for (name, value) in request_headers(&none, &secret_headers, hop == 0) {
            request = request.set(&name, &value);
        }
        let answer = match request.call() {
            Ok(answer) | Err(ureq::Error::Status(_, answer)) => answer,
            Err(ureq::Error::Transport(e)) => return Ok(Err(e.to_string())),
        };
        let status = answer.status();
        if (300..400).contains(&status)
            && let Some(location) = answer.header("Location")
        {
            let Some(next) = join_location(&at, location) else {
                return Ok(Err(
                    "it was sent on to an address arc can't read".to_string()
                ));
            };
            at = next;
            continue;
        }
        let retry_after = retry_after(&answer);
        let mut body = Vec::new();
        if want_body
            && status == 200
            && let Err(e) = answer.into_reader().take(BODY_BYTES).read_to_end(&mut body)
        {
            return Ok(Err(format!("the answer broke off: {e}")));
        }
        return Ok(Ok(AddressAnswer {
            status,
            retry_after,
            body,
        }));
    }
    Ok(Err(format!("more than {MAX_REDIRECTS} redirects")))
}

/// A build without `http-fetch` carries no request.
#[cfg(not(feature = "http-fetch"))]
pub(crate) fn ask_address(
    step: &str,
    _url: &str,
    _headers_env: &indexmap::IndexMap<String, serde_yaml::Value>,
    _secret: impl Fn(&str) -> Option<String>,
    _limit: Duration,
    _want_body: bool,
) -> Result<std::result::Result<AddressAnswer, String>> {
    Err(super::transport_missing(step, "wait", "http-fetch"))
}
