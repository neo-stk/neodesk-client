//! The `wazuh_agent` object of a fleet.run command, checked into a typed
//! job (docs/wazuh-agent-job.md). Nothing of a job that fails a check
//! runs.

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::text::{self, Version};

/// The largest package the client downloads.
pub const MAX_PACKAGE: u64 = 200 * 1024 * 1024;
const MAX_PACKAGES: usize = 8;
const MAX_URL: usize = 2048;
/// The largest policy file the client writes.
pub const MAX_POLICY: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Ensure,
    Report,
    /// Uninstall the agent NeoDesk manages
    Remove,
    /// Add NeoDesk's block to an agent someone else installed
    Manage,
    /// Install a newer package over the agent NeoDesk manages
    Upgrade,
}

/// The configuration-check (SCA) policy the server generated for this
/// installation: written as it is into the agent's folder and named in
/// NeoDesk's block. The client never builds policy text itself.
#[derive(Clone, PartialEq, Eq)]
pub struct Policy {
    /// The file's name (`text::is_policy_name`)
    pub name: String,
    pub content: String,
}

/// The policy's text stays out of every log line and result.
impl std::fmt::Debug for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Policy")
            .field("name", &self.name)
            .field("bytes", &self.content.len())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manager {
    pub address: String,
    pub port: u16,
    pub protocol: String,
    pub version: Version,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub os: String,
    pub arch: String,
    pub format: String,
    pub version: Version,
    pub url: String,
    /// 128 lowercase hex digits
    pub sha512: String,
    pub size: Option<u64>,
}

/// The agent NeoDesk registered for this device, with its key. The key
/// is wiped when the enrolment is dropped and never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Enrolment {
    pub agent_id: String,
    pub agent_name: String,
    key: String,
}

impl Enrolment {
    pub fn new(agent_id: String, agent_name: String, key: String) -> Self {
        Self {
            agent_id,
            agent_name,
            key,
        }
    }

    /// The line of `client.keys`
    pub fn keys_line(&self) -> Result<String, text::Invalid> {
        text::keys_line(&self.agent_id, &self.agent_name, &self.key)
    }

    /// The key's fingerprint (docs/wazuh-agent-job.md).
    pub fn key_fp(&self) -> String {
        super::agent::key_fingerprint(self.key.as_bytes())
    }
}

impl std::fmt::Debug for Enrolment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Enrolment")
            .field("agent_id", &self.agent_id)
            .field("agent_name", &self.agent_name)
            .field("key", &"<hidden>")
            .finish()
    }
}

impl Drop for Enrolment {
    fn drop(&mut self) {
        wipe(&mut self.key);
    }
}

/// Overwrites a string's bytes before it is freed.
pub fn wipe(value: &mut String) {
    let mut bytes = std::mem::take(value).into_bytes();
    bytes.iter_mut().for_each(|b| *b = 0);
    std::hint::black_box(&bytes);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub action: Action,
    pub connection: String,
    pub manager: Option<Manager>,
    pub packages: Vec<Package>,
    /// Values of the labels in the order of [`text::LABEL_KEYS`]
    pub labels: [String; 3],
    pub audit_file: bool,
    /// The install this job belongs to; only echoed
    pub reference: String,
    /// The server says that the agent here is one a former NeoDesk server of
    /// this computer managed: ensure, manage and remove take its record.
    /// Never an agent NeoDesk doesn't manage: that is the action `manage`
    pub take_over: bool,
    pub enrolment: Option<Enrolment>,
    /// The agent remove, manage and upgrade are for
    pub agent_id: String,
    /// The policy file ensure and manage place
    pub policy: Option<Policy>,
}

/// Why a job is refused before anything runs: the code and the field.
#[derive(Debug, PartialEq, Eq)]
pub struct Bad {
    pub code: &'static str,
    pub field: &'static str,
}

fn bad(code: &'static str, field: &'static str) -> Bad {
    Bad { code, field }
}

fn invalid(field: &'static str) -> Bad {
    bad("invalid_job", field)
}

fn text_of<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// An id the server gives: `[A-Za-z0-9_-]{1,64}`.
fn is_token(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Reads and checks the `wazuh_agent` object of a fleet.run command.
pub fn parse(object: &Value) -> Result<Job, Bad> {
    if !object.is_object() {
        return Err(invalid("wazuh_agent"));
    }
    if object.get("v").and_then(Value::as_i64) != Some(1) {
        return Err(invalid("v"));
    }
    let action = match text_of(object, "action").unwrap_or("") {
        "ensure" => Action::Ensure,
        "report" => Action::Report,
        "remove" => Action::Remove,
        "manage" => Action::Manage,
        "upgrade" => Action::Upgrade,
        _ => return Err(invalid("action")),
    };
    let connection = text_of(object, "connection").unwrap_or("").to_owned();
    if !connection.is_empty() && !is_token(&connection) {
        return Err(invalid("connection"));
    }
    let reference = text_of(object, "ref").unwrap_or("").to_owned();
    if !reference.is_empty() && !is_token(&reference) {
        return Err(invalid("ref"));
    }
    let mut job = Job {
        action,
        connection,
        manager: None,
        packages: Vec::new(),
        labels: Default::default(),
        audit_file: false,
        reference,
        take_over: false,
        enrolment: None,
        agent_id: String::new(),
        policy: None,
    };
    if action == Action::Report {
        return Ok(job);
    }
    // NeoDesk's state names the connection: every other action needs one
    if job.connection.is_empty() {
        return Err(invalid("connection"));
    }
    job.take_over = match object.get("take_over") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or(invalid("take_over"))?,
    };
    let enrolment = object.get("enrolment").filter(|v| !v.is_null());
    if action != Action::Ensure {
        // These act on an agent that is there, named by its id; none of
        // them carries a key
        job.agent_id = text_of(object, "agent_id").unwrap_or("").to_owned();
        if !text::is_agent_id(&job.agent_id) {
            return Err(invalid("agent_id"));
        }
        if enrolment.is_some() {
            return Err(invalid("enrolment"));
        }
    }
    if action == Action::Remove {
        return Ok(job);
    }
    job.manager = Some(parse_manager(
        object.get("manager").unwrap_or(&Value::Null),
    )?);
    if matches!(action, Action::Ensure | Action::Upgrade) {
        job.packages = parse_packages(object, job.manager.as_ref().map(|m| m.version))?;
    }
    if action == Action::Upgrade {
        return Ok(job);
    }
    job.labels = parse_labels(object.get("labels").unwrap_or(&Value::Null))?;
    job.audit_file = object
        .get("audit_file")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    job.policy = match object.get("sca_policy") {
        None | Some(Value::Null) => None,
        Some(policy) => Some(parse_policy(policy)?),
    };
    if action == Action::Manage {
        return Ok(job);
    }
    if let Some(enrolment) = enrolment {
        let field = |key: &str| text_of(enrolment, key).unwrap_or("").to_owned();
        let parsed = Enrolment::new(field("agent_id"), field("agent_name"), field("key"));
        match parsed.keys_line() {
            Ok(mut line) => wipe(&mut line),
            Err(_) => return Err(invalid("enrolment")),
        }
        job.enrolment = Some(parsed);
    }
    Ok(job)
}

fn parse_packages(object: &Value, manager_version: Option<Version>) -> Result<Vec<Package>, Bad> {
    let packages = object
        .get("packages")
        .and_then(Value::as_array)
        .ok_or(invalid("packages"))?;
    if packages.is_empty() || packages.len() > MAX_PACKAGES {
        return Err(invalid("packages"));
    }
    let mut out = Vec::with_capacity(packages.len());
    for package in packages {
        let package = parse_package(package)?;
        if Some(package.version) > manager_version {
            return Err(bad("package_newer_than_manager", "packages"));
        }
        out.push(package);
    }
    Ok(out)
}

fn parse_labels(labels: &Value) -> Result<[String; 3], Bad> {
    let mut out: [String; 3] = Default::default();
    if !labels.is_object() || labels.as_object().map_or(0, |o| o.len()) > text::LABEL_KEYS.len() {
        return Err(invalid("labels"));
    }
    for (key, value) in labels.as_object().into_iter().flatten() {
        let at = text::LABEL_KEYS
            .iter()
            .position(|known| known == key)
            .ok_or(invalid("labels"))?;
        let value = value.as_str().ok_or(invalid("labels"))?;
        text::check_label(value).map_err(|_| invalid("labels"))?;
        out[at] = value.to_owned();
    }
    if out[0].is_empty() {
        return Err(invalid("labels"));
    }
    if !out[1].is_empty() && !out[1].starts_with("https://") {
        return Err(invalid("labels"));
    }
    Ok(out)
}

/// `{"name": "neodesk-….yml", "sha256": "<64 hex>", "content": "<text>"}`:
/// the name one NeoDesk's own, the text at most [`MAX_POLICY`] bytes
/// without NUL, and its SHA-256 the one named.
fn parse_policy(policy: &Value) -> Result<Policy, Bad> {
    let field = |key: &str| text_of(policy, key).unwrap_or("");
    let (name, content, sha256) = (field("name"), field("content"), field("sha256"));
    if !policy.is_object()
        || !text::is_policy_name(name)
        || content.is_empty()
        || content.len() > MAX_POLICY
        || content.contains('\0')
        || !is_hex(sha256, 64)
    {
        return Err(invalid("sca_policy"));
    }
    let got: String = Sha256::digest(content.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if !got.eq_ignore_ascii_case(sha256) {
        return Err(invalid("sca_policy"));
    }
    Ok(Policy {
        name: name.to_owned(),
        content: content.to_owned(),
    })
}

fn parse_manager(manager: &Value) -> Result<Manager, Bad> {
    if !manager.is_object() {
        return Err(invalid("manager"));
    }
    let address = text_of(manager, "address").unwrap_or("").to_owned();
    text::check_address(&address).map_err(|_| invalid("manager.address"))?;
    let port = match manager.get("port") {
        None | Some(Value::Null) => 1514,
        Some(port) => port
            .as_u64()
            .filter(|p| (1..=65535).contains(p))
            .ok_or(invalid("manager.port"))? as u16,
    };
    let protocol = text_of(manager, "protocol").unwrap_or("tcp").to_owned();
    if protocol != "tcp" && protocol != "udp" {
        return Err(invalid("manager.protocol"));
    }
    let version = text_of(manager, "version")
        .and_then(text::parse_version)
        .ok_or(invalid("manager.version"))?;
    Ok(Manager {
        address,
        port,
        protocol,
        version,
    })
}

fn parse_package(package: &Value) -> Result<Package, Bad> {
    let os = text_of(package, "os").unwrap_or("");
    let arch = text_of(package, "arch").unwrap_or("");
    let format = text_of(package, "format").unwrap_or("");
    // macos stays accepted for the macOS part, which this version doesn't
    // run; a client picks only a package of its own system
    if !matches!(os, "windows" | "linux" | "macos")
        || !matches!(arch, "x86_64" | "aarch64" | "any")
        || !matches!(format, "msi" | "deb" | "rpm" | "pkg")
    {
        return Err(invalid("packages"));
    }
    let version = text_of(package, "version")
        .and_then(text::parse_version)
        .ok_or(invalid("packages"))?;
    let url = text_of(package, "url").unwrap_or("");
    let parsed = url::Url::parse(url).map_err(|_| invalid("packages"))?;
    if url.len() > MAX_URL
        || parsed.scheme() != "https"
        || parsed.host_str().unwrap_or("").is_empty()
    {
        return Err(invalid("packages"));
    }
    let sha512 = text_of(package, "sha512").unwrap_or("");
    if !is_hex(sha512, 128) {
        return Err(invalid("packages"));
    }
    let size = match package.get("size") {
        None | Some(Value::Null) => None,
        Some(size) => Some(
            size.as_u64()
                .filter(|s| *s > 0 && *s <= MAX_PACKAGE)
                .ok_or(invalid("packages"))?,
        ),
    };
    Ok(Package {
        os: os.to_owned(),
        arch: arch.to_owned(),
        format: format.to_owned(),
        version,
        url: parsed.to_string(),
        sha512: sha512.to_ascii_lowercase(),
        size,
    })
}

/// The package for this device: the first whose os, arch and format fit.
pub fn pick<'a>(
    packages: &'a [Package],
    os: &str,
    arch: &str,
    format: &str,
) -> Option<&'a Package> {
    packages
        .iter()
        .find(|p| p.os == os && (p.arch == arch || p.arch == "any") && p.format == format)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ensure() -> Value {
        json!({
            "v": 1, "action": "ensure", "connection": "8c0f3a51e2d94b7c", "ref": "3f9c0d7e21b84a6f",
            "manager": {"address": "wazuh.example.com", "port": 1514, "version": "4.14.11"},
            "packages": [
                {"os": "linux", "arch": "x86_64", "format": "deb", "version": "4.14.11",
                 "url": "https://packages.wazuh.com/4.x/apt/pool/main/w/wazuh-agent/wazuh-agent_4.14.11-1_amd64.deb",
                 "sha512": "ab".repeat(64), "size": 13673850},
                {"os": "windows", "arch": "any", "format": "msi", "version": "4.14.11",
                 "url": "https://packages.wazuh.com/4.x/windows/wazuh-agent-4.14.11-1.msi", "sha512": "CD".repeat(64)}
            ],
            "labels": {"neodesk.device_id": "123456789", "neodesk.url": "https://desk.example.com/devices?open=123456789", "neodesk.org": "org-1"},
            "audit_file": true,
            "enrolment": {"agent_id": "017", "agent_name": "pc-01-123456789", "key": "0f".repeat(32)}
        })
    }

    fn with(mut job: Value, path: &[&str], value: Value) -> Value {
        let mut at = &mut job;
        for key in &path[..path.len() - 1] {
            at = match key.parse::<usize>() {
                Ok(n) => &mut at[n],
                Err(_) => &mut at[*key],
            };
        }
        at[path[path.len() - 1]] = value;
        job
    }

    #[test]
    fn a_complete_ensure_parses() {
        let job = parse(&ensure()).unwrap();
        assert_eq!(job.action, Action::Ensure);
        assert_eq!(job.manager.as_ref().unwrap().version, Version(4, 14, 11));
        assert_eq!(job.packages.len(), 2);
        assert_eq!(job.packages[1].sha512, "cd".repeat(64));
        assert_eq!(job.labels[2], "org-1");
        assert!(job.audit_file && !job.take_over);
        assert_eq!(job.reference, "3f9c0d7e21b84a6f");
        // An old server's manage_existing is ignored like any unknown member
        let old = parse(&with(ensure(), &["manage_existing"], json!(true))).unwrap();
        assert!(!old.take_over);
        assert!(
            parse(&with(ensure(), &["take_over"], json!(true)))
                .unwrap()
                .take_over
        );
        let enrolment = job.enrolment.as_ref().unwrap();
        assert_eq!(enrolment.agent_id, "017");
        assert!(
            !format!("{job:?}").contains(&"0f".repeat(32)),
            "the key shows in Debug"
        );
        assert_eq!(
            pick(&job.packages, "linux", "x86_64", "deb")
                .unwrap()
                .format,
            "deb"
        );
        assert_eq!(
            pick(&job.packages, "windows", "x86_64", "msi")
                .unwrap()
                .arch,
            "any"
        );
        assert!(pick(&job.packages, "linux", "aarch64", "deb").is_none());
        assert!(pick(&job.packages, "linux", "x86_64", "rpm").is_none());
    }

    #[test]
    fn report_needs_nothing_else() {
        let job = parse(&json!({"v": 1, "action": "report"})).unwrap();
        assert_eq!(job.action, Action::Report);
        assert!(job.manager.is_none() && job.packages.is_empty());
    }

    #[test]
    fn a_package_above_the_manager_is_refused() {
        let job = with(ensure(), &["packages", "0", "version"], json!("4.14.12"));
        assert_eq!(
            parse(&job).unwrap_err(),
            bad("package_newer_than_manager", "packages")
        );
        let job = with(ensure(), &["manager", "version"], json!("4.10.5"));
        assert_eq!(parse(&job).unwrap_err().code, "package_newer_than_manager");
    }

    #[test]
    fn every_field_is_checked() {
        let cases: Vec<(&[&str], Value, &str)> = vec![
            (&["v"], json!(2), "v"),
            (&["action"], json!("teleport"), "action"),
            (&["connection"], json!("a b"), "connection"),
            (&["connection"], json!(""), "connection"),
            (&["ref"], json!("a/b"), "ref"),
            (&["ref"], json!("r".repeat(65)), "ref"),
            (&["take_over"], json!("yes"), "take_over"),
            (
                &["manager", "address"],
                json!("x</address>"),
                "manager.address",
            ),
            (&["manager", "port"], json!(70000), "manager.port"),
            (&["manager", "protocol"], json!("sctp"), "manager.protocol"),
            (&["manager", "version"], json!("latest"), "manager.version"),
            (
                &["packages", "0", "url"],
                json!("http://packages.wazuh.com/x.deb"),
                "packages",
            ),
            (
                &["packages", "0", "sha512"],
                json!("ab".repeat(63)),
                "packages",
            ),
            (
                &["packages", "0", "sha512"],
                json!(format!("{}zz", "ab".repeat(63))),
                "packages",
            ),
            (
                &["packages", "0", "size"],
                json!(MAX_PACKAGE + 1),
                "packages",
            ),
            (&["packages", "0", "format"], json!("exe"), "packages"),
            (&["labels", "neodesk.org"], json!("A & B"), "labels"),
            (&["labels", "neodesk.url"], json!("http://desk"), "labels"),
            (&["labels", "other"], json!("x"), "labels"),
            (&["labels", "neodesk.device_id"], json!(""), "labels"),
            (&["enrolment", "key"], json!("0f".repeat(31)), "enrolment"),
            (&["enrolment", "agent_name"], json!("a b"), "enrolment"),
            (&["enrolment", "agent_id"], json!("1"), "enrolment"),
        ];
        for (path, value, field) in cases {
            let job = with(ensure(), path, value.clone());
            let err = parse(&job).expect_err(&format!("{path:?} = {value}"));
            assert_eq!(err, invalid(field), "{path:?} = {value}");
        }
        assert_eq!(
            parse(&json!({"v": 1, "action": "remove"})).unwrap_err(),
            invalid("connection")
        );
        assert_eq!(
            parse(&with(ensure(), &["packages"], json!([]))).unwrap_err(),
            invalid("packages")
        );
        let many = Value::Array((0..9).map(|_| ensure()["packages"][0].clone()).collect());
        assert_eq!(
            parse(&with(ensure(), &["packages"], many)).unwrap_err(),
            invalid("packages")
        );
    }

    fn policy_of(content: &str) -> Value {
        let sha: String = Sha256::digest(content.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        json!({"name": "neodesk-client.yml", "sha256": sha, "content": content})
    }

    const POLICY: &str = "policy:\n  id: neodesk_client\n";

    #[test]
    fn remove_needs_the_connection_and_the_agent_only() {
        let job = parse(
            &json!({"v": 1, "action": "remove", "connection": "c-1", "ref": "r",
            "agent_id": "017"}),
        )
        .unwrap();
        assert_eq!(job.action, Action::Remove);
        assert_eq!(job.agent_id, "017");
        assert!(job.manager.is_none() && job.packages.is_empty() && job.policy.is_none());
        for (member, value) in [
            ("agent_id", json!("17")),
            ("agent_id", json!("abc")),
            ("agent_id", Value::Null),
            ("connection", json!("")),
        ] {
            let mut bad =
                json!({"v": 1, "action": "remove", "connection": "c-1", "agent_id": "017"});
            bad[member] = value.clone();
            assert_eq!(
                parse(&bad).unwrap_err(),
                invalid(member),
                "{member} = {value}"
            );
        }
        // No action but ensure carries a key
        let keyed = json!({"v": 1, "action": "remove", "connection": "c-1", "agent_id": "017",
            "enrolment": {"agent_id": "017", "agent_name": "pc", "key": "0f".repeat(32)}});
        assert_eq!(parse(&keyed).unwrap_err(), invalid("enrolment"));
    }

    fn manage() -> Value {
        json!({"v": 1, "action": "manage", "connection": "c-1", "ref": "r", "agent_id": "017",
            "manager": {"address": "wazuh.example.com", "port": 1514, "protocol": "tcp", "version": "4.14.11"},
            "labels": {"neodesk.device_id": "123456789"}, "audit_file": true,
            "sca_policy": policy_of(POLICY)})
    }

    #[test]
    fn manage_takes_the_block_and_the_policy_but_no_package_or_key() {
        let job = parse(&manage()).unwrap();
        assert_eq!(job.action, Action::Manage);
        assert_eq!(job.labels[0], "123456789");
        assert!(job.audit_file && job.packages.is_empty() && job.enrolment.is_none());
        let policy = job.policy.as_ref().unwrap();
        assert_eq!(
            (policy.name.as_str(), policy.content.as_str()),
            ("neodesk-client.yml", POLICY)
        );
        assert!(
            !format!("{job:?}").contains("neodesk_client"),
            "the policy's text is in Debug"
        );
        let mut no_manager = manage();
        no_manager.as_object_mut().unwrap().remove("manager");
        assert_eq!(parse(&no_manager).unwrap_err(), invalid("manager"));
        let mut keyed = manage();
        keyed["enrolment"] = json!({"agent_id": "017", "agent_name": "pc", "key": "0f".repeat(32)});
        assert_eq!(parse(&keyed).unwrap_err(), invalid("enrolment"));
        let mut no_policy = manage();
        no_policy.as_object_mut().unwrap().remove("sca_policy");
        assert!(parse(&no_policy).unwrap().policy.is_none());
    }

    #[test]
    fn a_policy_is_taken_only_whole_and_as_hashed() {
        let mut wrong_hash = policy_of(POLICY);
        wrong_hash["content"] = json!("policy:\n  id: other\n");
        let mut wrong_name = policy_of(POLICY);
        wrong_name["name"] = json!("ossec.conf");
        let mut traversal = policy_of(POLICY);
        traversal["name"] = json!("../neodesk.yml");
        let too_large = policy_of(&"x".repeat(MAX_POLICY + 1));
        for bad in [
            wrong_hash,
            wrong_name,
            traversal,
            too_large,
            policy_of("a\0b"),
            policy_of(""),
            json!("neodesk-client.yml"),
        ] {
            for action in [manage(), ensure()] {
                let job = with(action, &["sca_policy"], bad.clone());
                assert_eq!(parse(&job).unwrap_err(), invalid("sca_policy"), "{bad}");
            }
        }
        let job = parse(&with(ensure(), &["sca_policy"], policy_of(POLICY))).unwrap();
        assert_eq!(job.policy.unwrap().content, POLICY);
    }

    #[test]
    fn upgrade_takes_packages_and_never_one_above_the_manager() {
        let up = json!({"v": 1, "action": "upgrade", "connection": "c-1", "ref": "r", "agent_id": "017",
            "manager": {"address": "wazuh.example.com", "version": "4.14.11"},
            "packages": ensure()["packages"].clone()});
        let job = parse(&up).unwrap();
        assert_eq!(job.action, Action::Upgrade);
        assert_eq!(job.packages.len(), 2);
        assert!(job.policy.is_none() && job.labels[0].is_empty());
        let newer = with(up.clone(), &["packages", "0", "version"], json!("4.14.12"));
        assert_eq!(
            parse(&newer).unwrap_err().code,
            "package_newer_than_manager"
        );
        let mut none = up.clone();
        none.as_object_mut().unwrap().remove("packages");
        assert_eq!(parse(&none).unwrap_err(), invalid("packages"));
        let mac = with(
            up,
            &["packages"],
            json!([{"os": "macos", "arch": "aarch64", "format": "pkg", "version": "4.14.11",
                "url": "https://packages.wazuh.com/4.x/macos/wazuh-agent-4.14.11-1.arm64.pkg", "sha512": "ab".repeat(64)}]),
        );
        assert_eq!(parse(&mac).unwrap().packages[0].format, "pkg");
    }

    #[test]
    fn the_key_is_wiped() {
        let mut key = "0f".repeat(32);
        wipe(&mut key);
        assert!(key.is_empty());
    }
}
