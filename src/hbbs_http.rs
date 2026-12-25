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
pub mod pairing;
pub mod pairing_proof;
pub mod record_age;
pub mod record_upload;
pub mod recording_rule;
mod refusal_report;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub mod resource_policy;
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
