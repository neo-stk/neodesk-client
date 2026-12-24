//! How old an audit record may be for the server to keep its time. An older
//! one would be stored with a wrong time, so it isn't sent
//! (docs/hybrid-encryption.md in neodesk, Audit records).
//!
//! The server says it in the sealed answer to a heartbeat. One that says
//! nothing there takes 48 hours when it has a hybrid key (4.3.0). Those before
//! it, up to 4.2.1, and RustDesk's know no age and give a record the time it
//! comes, which is close enough within an hour.

use serde_json::Value;
use std::sync::Mutex;

/// In [`super::sync`]'s sealed heartbeat answer.
pub const FIELD: &str = "audit_max_age_seconds";

const WITH_HYBRID_KEY: u64 = 48 * 3600;
const WITHOUT: u64 = 3600;

/// The API server that answered, and what it takes.
static SAID: Mutex<Option<(String, u64)>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Takes {
    Yes,
    TooOld,
    /// The server hasn't said it yet.
    NotKnown,
}

fn unsaid(hybrid: bool) -> u64 {
    if hybrid { WITH_HYBRID_KEY } else { WITHOUT }
}

/// `field` of a sealed answer of `server`, `hybrid` when it came in format 2.
pub fn note(server: &str, field: Option<&Value>, hybrid: bool) {
    let takes = field.and_then(Value::as_u64).unwrap_or(unsaid(hybrid));
    *SAID.lock().unwrap() = Some((server.to_owned(), takes));
}

/// Whether `server` keeps the time of `record`, which has its age when it
/// waited. `key`: whether the server's key is a hybrid one, None without a key.
pub fn takes(server: &str, record: &Value, key: Option<bool>) -> Takes {
    let said = SAID.lock().unwrap().clone();
    decide(
        record["age_seconds"].as_u64().unwrap_or(0),
        said.filter(|(of, _)| of == server).map(|(_, takes)| takes),
        key,
    )
}

fn decide(age: u64, said: Option<u64>, key: Option<bool>) -> Takes {
    // Without a key it seals no answer and so never says anything
    let Some(hybrid) = key else {
        return if age <= WITHOUT { Takes::Yes } else { Takes::TooOld };
    };
    match said {
        Some(takes) if age <= takes => Takes::Yes,
        Some(_) => Takes::TooOld,
        None if age <= unsaid(hybrid) => Takes::Yes,
        None => Takes::NotKnown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY: u64 = 24 * 3600;

    /// A wrong time in the audit log is worse than a missing record.
    #[test]
    fn a_record_goes_only_to_a_server_that_keeps_its_time() {
        for (age, said, key, want) in [
            // RustDesk's server
            (0, None, None, Takes::Yes),
            (3600, None, None, Takes::Yes),
            (3601, None, None, Takes::TooOld),
            // 4.2.1 and older, first not heard of yet after a start
            (3600, None, Some(false), Takes::Yes),
            (3601, None, Some(false), Takes::NotKnown),
            (3601, Some(WITHOUT), Some(false), Takes::TooOld),
            // 4.3.0
            (2 * DAY, None, Some(true), Takes::Yes),
            (2 * DAY + 1, None, Some(true), Takes::NotKnown),
            (2 * DAY + 1, Some(WITH_HYBRID_KEY), Some(true), Takes::TooOld),
            // One that says it, whatever key it has
            (7 * DAY, Some(7 * DAY), Some(true), Takes::Yes),
            (7 * DAY, Some(7 * DAY), Some(false), Takes::Yes),
            (7 * DAY + 1, Some(7 * DAY), Some(true), Takes::TooOld),
            (DAY, Some(DAY - 1), Some(true), Takes::TooOld),
        ] {
            assert_eq!(decide(age, said, key), want, "{age} {said:?} {key:?}");
        }
    }

    #[test]
    fn what_a_server_said_counts_for_it_alone() {
        let old = json!({"age_seconds": 5 * DAY});
        note("https://a.example", Some(&json!(7 * DAY)), true);
        assert_eq!(takes("https://a.example", &old, Some(true)), Takes::Yes);
        assert_eq!(takes("https://b.example", &old, Some(true)), Takes::NotKnown);
        // Nothing said, or nothing that is a number: 4.3.0
        for field in [None, Some(json!("7 days")), Some(json!(-1))] {
            note("https://a.example", field.as_ref(), true);
            assert_eq!(takes("https://a.example", &old, Some(true)), Takes::TooOld);
        }
    }
}
