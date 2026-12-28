//! First request: learn size, range support and validators, and keep the
//! connection open so it becomes worker #0.

use crate::error::{DlError, Result};
use reqwest::header::{self, HeaderMap};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::time::Duration;

pub struct ProbeResult {
    pub final_url: url::Url,
    pub total: Option<u64>,
    /// Server answered 206 to `bytes=0-` and sends plain bytes.
    pub ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub disposition_name: Option<String>,
    /// The open response, positioned at byte 0.
    pub response: Option<Response>,
}

pub fn apply_headers(mut rb: RequestBuilder, headers: &[(String, String)]) -> RequestBuilder {
    for (k, v) in headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    rb
}

pub async fn probe(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<ProbeResult> {
    let rb = client
        .get(url)
        .header(header::RANGE, "bytes=0-")
        .header(header::ACCEPT_ENCODING, "identity");
    let resp = apply_headers(rb, headers).send().await?;
    let status = resp.status();
    check_throttle(&resp)?;
    let h = resp.headers().clone();
    let final_url = resp.url().clone();

    let etag = header_str(&h, header::ETAG);
    let last_modified = header_str(&h, header::LAST_MODIFIED);
    let disposition_name = header_str(&h, header::CONTENT_DISPOSITION)
        .and_then(|v| crate::filename::from_content_disposition(&v));
    let encoded = header_str(&h, header::CONTENT_ENCODING)
        .map(|e| !e.eq_ignore_ascii_case("identity"))
        .unwrap_or(false);

    match status {
        StatusCode::PARTIAL_CONTENT => {
            let cr = header_str(&h, header::CONTENT_RANGE).unwrap_or_default();
            let (start, _end, total) =
                parse_content_range(&cr).ok_or(DlError::BadContentRange(cr.clone()))?;
            if start != 0 {
                return Err(DlError::BadContentRange(cr));
            }
            Ok(ProbeResult {
                final_url,
                total,
                ranges: total.is_some() && !encoded,
                etag,
                last_modified,
                disposition_name,
                response: Some(resp),
            })
        }
        s if s.is_success() => Ok(ProbeResult {
            final_url,
            total: if encoded { None } else { resp.content_length() },
            ranges: false,
            etag,
            last_modified,
            disposition_name,
            response: Some(resp),
        }),
        // empty file: bytes=0- is unsatisfiable
        StatusCode::RANGE_NOT_SATISFIABLE => Ok(ProbeResult {
            final_url,
            total: Some(0),
            ranges: false,
            etag,
            last_modified,
            disposition_name,
            response: None,
        }),
        s => Err(DlError::Status(s.as_u16())),
    }
}

pub fn header_str(h: &HeaderMap, name: header::HeaderName) -> Option<String> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
}

/// `bytes 100-199/1000` -> (100, 199, Some(1000)); total may be `*`.
pub fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let v = v.trim().strip_prefix("bytes")?.trim();
    let (range, total) = v.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse().ok()?)
    };
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?, total))
}

/// 429 / 503 -> `Throttled` with the server's `Retry-After`.
pub fn check_throttle(resp: &Response) -> Result<()> {
    let s = resp.status();
    if s == StatusCode::TOO_MANY_REQUESTS || s == StatusCode::SERVICE_UNAVAILABLE {
        let retry_after = header_str(resp.headers(), header::RETRY_AFTER)
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs);
        return Err(DlError::Throttled {
            status: s.as_u16(),
            retry_after,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn content_range() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some((0, 99, Some(1000)))
        );
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, 9, None)));
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }
}
