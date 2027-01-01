use hbb_common::ResultType;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

#[cfg(feature = "flutter")]
pub mod account;
mod branding_answer;
// The image crate is a desktop dependency; elsewhere the icon is ignored.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub mod branding_icon;
pub mod neodesk;
pub mod downloader;
pub mod enrollment;
mod http_client;
#[cfg(test)]
pub(crate) use http_client::tests::ran_in_own_process;
pub mod pairing;
pub mod pairing_proof;
pub(crate) mod poll;
pub mod record_age;
pub mod record_upload;
pub mod recording_rule;
mod refusal_report;
pub mod data_protection;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub mod resource_policy;
// Device verification with the security chip (#1465): the service proves
// its chip over the device API.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub mod attestation;
pub mod result_pace;
pub mod seal_sequence;
pub mod signed_answer;
pub mod sealed_calls;
#[cfg(not(target_os = "ios"))]
pub mod sealed_rule;
#[cfg(not(target_os = "ios"))]
pub mod sealed_turn;
pub mod sync;
pub(crate) use http_client::create_https_client_without_redirects;
pub use http_client::{
    create_http_client_async, create_http_client_async_with_url,
    create_http_client_async_with_url_strict, create_http_client_with_url,
    get_url_for_tls,
};
pub use http_client::{create_http_client_with_url_strict, create_pinned_https_client, same_https_origin};

/// The body of `response`, None when it is larger than `max` bytes: it is
/// read in parts, and no further than that.
pub async fn body_up_to(
    mut response: reqwest::Response,
    max: usize,
) -> reqwest::Result<Option<Vec<u8>>> {
    if response.content_length().unwrap_or(0) > max as u64 {
        return Ok(None);
    }
    let mut body = Vec::new();
    while let Some(part) = response.chunk().await? {
        if part.len() > max - body.len() {
            return Ok(None);
        }
        body.extend_from_slice(&part);
    }
    Ok(Some(body))
}

#[derive(Debug)]
pub enum HbbHttpResponse<T> {
    ErrorFormat,
    Error(String),
    DataTypeFormat,
    Data(T),
}

impl<T: DeserializeOwned> HbbHttpResponse<T> {
    pub fn parse(body: &str) -> ResultType<Self> {
        let map = serde_json::from_str::<Map<String, Value>>(body)?;
        if let Some(error) = map.get("error") {
            if let Some(err) = error.as_str() {
                Ok(Self::Error(err.to_owned()))
            } else {
                Ok(Self::ErrorFormat)
            }
        } else {
            match serde_json::from_value(Value::Object(map)) {
                Ok(v) => Ok(Self::Data(v)),
                Err(_) => Ok(Self::DataTypeFormat),
            }
        }
    }
}
