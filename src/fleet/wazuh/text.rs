//! The texts of the Wazuh agent job that need no I/O: NeoDesk's block in
//! the agent's `ossec.conf`, the `client.keys` line, the agent's state
//! file and version files, and the checks of every value that goes into
//! them. Standard library only, so its tests run with
//! `rustc --edition 2021 --test src/fleet/wazuh/text.rs`.

use std::fmt::Write as _;

/// The first and the last line of NeoDesk's block, exactly. Only a line
/// that is one of them (spaces and tabs around it aside), outside any
/// other comment and outside CDATA, is a marker.
pub const BEGIN: &str = "<!-- NeoDesk begin: managed by NeoDesk, changes here are replaced -->";
pub const END: &str = "<!-- NeoDesk end -->";

/// The label keys the block writes, in this order.
pub const LABEL_KEYS: [&str; 3] = ["neodesk.device_id", "neodesk.url", "neodesk.org"];

/// What goes into the block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub address: String,
    pub port: u16,
    pub protocol: String,
    /// Whether the block names the manager (`<client><server>`). An agent
    /// NeoDesk manages without having installed it (the job's `manage`)
    /// keeps the manager it was installed with: its block has none.
    pub server: bool,
    /// Values of [`LABEL_KEYS`], in that order; an empty one is left out
    pub labels: [String; 3],
    /// The device audit file the agent reads; None writes no localfile
    pub audit_file: Option<String>,
    /// The configuration-check (SCA) policy file NeoDesk placed, by its
    /// full path; None names none
    pub policy: Option<String>,
}

/// Why a value can't go into the agent's configuration.
#[derive(Debug, PartialEq, Eq)]
pub struct Invalid(pub &'static str);

/// A manager address: a DNS name or an IPv4 or IPv6 address.
pub fn check_address(address: &str) -> Result<(), Invalid> {
    if address.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    let name = address.strip_suffix('.').unwrap_or(address);
    let ok = !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if ok {
        Ok(())
    } else {
        Err(Invalid("manager.address"))
    }
}

/// A label value: at most 256 characters, no control characters and no
/// character XML gives a meaning. Wazuh's XML reader decodes no entities,
/// so an escaped value would reach the alerts escaped: such values are
/// refused instead.
pub fn check_label(value: &str) -> Result<(), Invalid> {
    if value.chars().count() > 256
        || value
            .chars()
            .any(|c| c.is_control() || "<>&\"'".contains(c))
    {
        return Err(Invalid("labels"));
    }
    Ok(())
}

/// A path for `<location>`: absolute, one line, no XML characters.
pub fn check_location(path: &str) -> Result<(), Invalid> {
    check_path(path, "audit_file")
}

/// An absolute path of one line without XML characters; `what` names the
/// value when it isn't one.
fn check_path(path: &str, what: &'static str) -> Result<(), Invalid> {
    let absolute = path.starts_with('/') || path.get(1..3) == Some(":\\");
    if !absolute || path.len() > 512 || path.chars().any(|c| c.is_control() || "<>&\"'".contains(c))
    {
        return Err(Invalid(what));
    }
    Ok(())
}

/// The name of a policy file NeoDesk places: `neodesk`, then up to 56 of
/// `[a-z0-9_-]`, then `.yml`. No other file of the agent's folder has
/// such a name, so a policy can never replace one of Wazuh's.
pub fn is_policy_name(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix("neodesk")
        .and_then(|rest| rest.strip_suffix(".yml"))
    else {
        return false;
    };
    middle.len() <= 56
        && middle
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// `value` with the five XML characters escaped. The checks above refuse
/// them, so this changes nothing for a value that passed; it stays as a
/// second guard.
pub fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

impl Block {
    /// Checks every value.
    pub fn check(&self) -> Result<(), Invalid> {
        check_address(&self.address)?;
        if self.port == 0 {
            return Err(Invalid("manager.port"));
        }
        if self.protocol != "tcp" && self.protocol != "udp" {
            return Err(Invalid("manager.protocol"));
        }
        for value in &self.labels {
            check_label(value)?;
        }
        if let Some(path) = &self.audit_file {
            check_location(path)?;
        }
        if let Some(path) = &self.policy {
            check_path(path, "sca_policy")?;
        }
        Ok(())
    }

    /// The block's text with `newline` between lines, ending in one.
    pub fn render(&self, newline: &str) -> String {
        let mut lines: Vec<String> = vec![
            BEGIN.to_owned(),
            "<ossec_config>".to_owned(),
            "  <client>".to_owned(),
        ];
        if self.server {
            lines.extend([
                "    <server>".to_owned(),
                format!("      <address>{}</address>", xml_escape(&self.address)),
                format!("      <port>{}</port>", self.port),
                format!("      <protocol>{}</protocol>", xml_escape(&self.protocol)),
                "    </server>".to_owned(),
            ]);
        }
        lines.extend([
            "    <enrollment>".to_owned(),
            "      <enabled>no</enabled>".to_owned(),
            "    </enrollment>".to_owned(),
            "  </client>".to_owned(),
        ]);
        let labels: Vec<(&str, &String)> = LABEL_KEYS
            .iter()
            .copied()
            .zip(self.labels.iter())
            .filter(|(_, value)| !value.is_empty())
            .collect();
        if !labels.is_empty() {
            lines.push("  <labels>".to_owned());
            for (key, value) in labels {
                lines.push(format!(
                    "    <label key=\"{key}\">{}</label>",
                    xml_escape(value)
                ));
            }
            lines.push("  </labels>".to_owned());
        }
        if let Some(path) = &self.audit_file {
            lines.push("  <localfile>".to_owned());
            lines.push(format!("    <location>{}</location>", xml_escape(path)));
            lines.push("    <log_format>json</log_format>".to_owned());
            lines.push("    <only-future-events>no</only-future-events>".to_owned());
            lines.push("  </localfile>".to_owned());
        }
        if let Some(path) = &self.policy {
            lines.push("  <sca>".to_owned());
            lines.push("    <policies>".to_owned());
            lines.push(format!("      <policy>{}</policy>", xml_escape(path)));
            lines.push("    </policies>".to_owned());
            lines.push("  </sca>".to_owned());
        }
        lines.push("</ossec_config>".to_owned());
        lines.push(END.to_owned());
        let mut out = lines.join(newline);
        out.push_str(newline);
        out
    }
}

/// Where NeoDesk's block is in a configuration: the byte range from the
/// start of its begin line to the end of its end line (with its line
/// break). None when there is no block. The scan knows XML comments and
/// CDATA sections: a marker inside either is text. A begin without an
/// end, a second begin, or an end without a begin before it is an error,
/// and nothing is guessed. It works on bytes, so any UTF-8 text is safe,
/// and both ends of the range are line starts.
pub fn find_block(conf: &str) -> Result<Option<(usize, usize)>, Invalid> {
    let bytes = conf.as_bytes();
    let mut begin: Option<usize> = None;
    let mut block: Option<(usize, usize)> = None;
    let mut at = 0;
    let mut line_start = true;
    while at < bytes.len() {
        if line_start {
            line_start = false;
            let line_end = find_bytes(&bytes[at..], b"\n").map_or(bytes.len(), |n| at + n);
            let line = trim_bytes(&bytes[at..line_end]);
            let after = (line_end + 1).min(bytes.len());
            if line == BEGIN.as_bytes() {
                if begin.is_some() || block.is_some() {
                    return Err(Invalid("block_damaged"));
                }
                begin = Some(at);
                at = after;
                line_start = true;
                continue;
            }
            if line == END.as_bytes() {
                let Some(start) = begin.take() else {
                    return Err(Invalid("block_damaged"));
                };
                block = Some((start, after));
                at = after;
                line_start = true;
                continue;
            }
        }
        let rest = &bytes[at..];
        let skip_to = if rest.starts_with(b"<!--") {
            find_bytes(&rest[4..], b"-->").map(|n| at + 4 + n + 3)
        } else if rest.starts_with(b"<![CDATA[") {
            find_bytes(&rest[9..], b"]]>").map(|n| at + 9 + n + 3)
        } else {
            if bytes[at] == b'\n' {
                line_start = true;
            }
            at += 1;
            continue;
        };
        // An unclosed comment or CDATA runs to the end of the file. Both
        // end in '>', so no line starts right after them.
        at = skip_to.unwrap_or(bytes.len());
    }
    if begin.is_some() {
        return Err(Invalid("block_damaged"));
    }
    Ok(block)
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn trim_bytes(mut b: &[u8]) -> &[u8] {
    while let [b' ' | b'\t' | b'\r', rest @ ..] = b {
        b = rest;
    }
    while let [rest @ .., b' ' | b'\t' | b'\r'] = b {
        b = rest;
    }
    b
}

/// Whether a block's text (from its begin line to its end line) holds
/// exactly one `<ossec_config>` element between the markers, with only
/// white space and comments around it.
pub fn single_element(block: &str) -> bool {
    let Some(first) = block.find('\n') else {
        return false;
    };
    let body = &block[first + 1..];
    let body = body.trim_end_matches(['\n', '\r', ' ', '\t']);
    let Some(last) = body.rfind('\n') else {
        return false;
    };
    if trim_bytes(body[last + 1..].as_bytes()) != END.as_bytes() {
        return false;
    }
    // Comments and white space out, then the inner text must be one
    // element: one opening at the start, its close at the end, no other
    // ossec_config inside
    let mut inner = String::new();
    let mut rest = &body[..last];
    while let Some(at) = rest.find("<!--") {
        inner.push_str(&rest[..at]);
        let Some(close) = rest[at + 4..].find("-->") else {
            return false;
        };
        rest = &rest[at + 4 + close + 3..];
    }
    inner.push_str(rest);
    let inner = inner.trim();
    inner.starts_with("<ossec_config>")
        && inner.ends_with("</ossec_config>")
        && inner.matches("<ossec_config").count() == 1
        && inner.matches("</ossec_config>").count() == 1
        && !inner.contains("<![CDATA[")
}

/// The line break the file uses: CRLF when its first line ends in one.
pub fn newline_of(conf: &str) -> &'static str {
    match conf.find('\n') {
        Some(at) if at > 0 && conf.as_bytes()[at - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

/// The configuration with `block` in place of NeoDesk's block, or after
/// the rest when it has none, and the block's text as written. `existing`
/// gets the text of the block found (None without one) and refuses it
/// when it is not the one NeoDesk wrote; nothing outside the block
/// changes. A result longer than `max` bytes is refused (the next read
/// would refuse it). The text is None when it would stay the same.
pub fn with_block(
    conf: &str,
    block: &Block,
    existing: impl FnOnce(Option<&str>) -> Result<(), Invalid>,
    max: usize,
) -> Result<(Option<String>, String), Invalid> {
    block.check()?;
    let newline = newline_of(conf);
    let text = block.render(newline);
    let found = find_block(conf)?;
    existing(found.map(|(start, end)| &conf[start..end]))?;
    let out = match found {
        Some((start, end)) => {
            let mut out = String::with_capacity(conf.len() + text.len());
            out.push_str(&conf[..start]);
            out.push_str(&text);
            out.push_str(&conf[end..]);
            out
        }
        None => {
            let mut out = conf.to_owned();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(newline);
            }
            out.push_str(newline);
            out.push_str(&text);
            out
        }
    };
    if out.len() > max {
        return Err(Invalid("too_large"));
    }
    Ok((if out == conf { None } else { Some(out) }, text))
}

/// The configuration without NeoDesk's block, for the block found in it as
/// [`with_block`] checks it with `existing`.
pub fn without_block(
    conf: &str,
    existing: impl FnOnce(Option<&str>) -> Result<(), Invalid>,
) -> Result<String, Invalid> {
    let found = find_block(conf)?;
    existing(found.map(|(start, end)| &conf[start..end]))?;
    let Some((start, end)) = found else {
        return Ok(conf.to_owned());
    };
    let before = &conf[..start];
    // The empty line with_block puts before a block it adds
    let before = before
        .strip_suffix(newline_of(conf))
        .filter(|rest| rest.ends_with('\n'))
        .unwrap_or(before);
    Ok(format!("{before}{}", &conf[end..]))
}

/// Whether NeoDesk's block of a configuration names a manager: NeoDesk
/// installed the agent then. In one it adopted, the rest of the file does.
pub fn block_names_manager(conf: &str) -> bool {
    matches!(find_block(conf), Ok(Some((start, end))) if first_server(&conf[start..end]).is_some())
}

/// The first `<server>`'s address and port of a configuration: of
/// NeoDesk's block when it has one, else of the whole file.
pub fn manager_of(conf: &str) -> Option<String> {
    // A block without a server (an agent NeoDesk manages but didn't
    // install) leaves the agent on the server of the rest of the file
    if let Ok(Some((start, end))) = find_block(conf) {
        if let Some(found) = first_server(&conf[start..end]) {
            return Some(found);
        }
    }
    first_server(conf)
}

/// How many managers NeoDesk records of an agent's configuration.
pub const MAX_SERVERS: usize = 4;

/// A manager an agent connects to: address, port and protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub address: String,
    pub port: u16,
    pub udp: bool,
}

impl Server {
    pub fn protocol(&self) -> &'static str {
        if self.udp {
            "udp"
        } else {
            "tcp"
        }
    }
}

/// `conf` with XML comments and CDATA sections blanked out, so what they
/// hold is never read as an element.
fn without_comments(conf: &str) -> String {
    let mut out = String::with_capacity(conf.len());
    let mut rest = conf;
    loop {
        let comment = rest.find("<!--");
        let cdata = rest.find("<![CDATA[");
        let (at, close) = match (comment, cdata) {
            (Some(c), Some(d)) if d < c => (d, "]]>"),
            (Some(c), _) => (c, "-->"),
            (None, Some(d)) => (d, "]]>"),
            (None, None) => {
                out.push_str(rest);
                return out;
            }
        };
        out.push_str(&rest[..at]);
        out.push(' ');
        match rest[at + 4..].find(close) {
            Some(end) => rest = &rest[at + 4 + end + close.len()..],
            None => return out,
        }
    }
}

/// The managers an agent's configuration names, in the file's order: every
/// `<server>` with an address that passes [`check_address`], its port (1514
/// when missing) and its protocol (`tcp` when missing, else `tcp` or
/// `udp`). Commented-out servers and those with another value are left
/// out. A name is given without a trailing dot (the isolation resolves it
/// that way). NeoDesk records the first [`MAX_SERVERS`] of them.
pub fn servers_of(conf: &str) -> Vec<Server> {
    let text = without_comments(conf);
    let mut out = Vec::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find("<server>") {
        let after = &rest[at + "<server>".len()..];
        let end = after.find("</server>").unwrap_or(after.len());
        let server = &after[..end];
        rest = &after[end..];
        let Some(address) = element(server, "address") else {
            continue;
        };
        if check_address(address).is_err() {
            continue;
        }
        let port = match element(server, "port") {
            None => 1514,
            Some(p) => match p.parse::<u16>() {
                Ok(p) if p > 0 => p,
                _ => continue,
            },
        };
        let udp = match element(server, "protocol")
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("tcp") => false,
            Some("udp") => true,
            _ => continue,
        };
        let address = if address.parse::<std::net::IpAddr>().is_ok() {
            address
        } else {
            address.strip_suffix('.').unwrap_or(address)
        };
        let s = Server {
            address: address.to_owned(),
            port,
            udp,
        };
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn first_server(scope: &str) -> Option<String> {
    let text = without_comments(scope);
    let mut rest = text.as_str();
    while let Some(at) = rest.find("<server>") {
        let after = &rest[at + "<server>".len()..];
        let server = &after[..after.find("</server>").unwrap_or(after.len())];
        if let Some(address) = element(server, "address") {
            if check_address(address).is_ok() {
                let port = element(server, "port")
                    .and_then(|p| p.parse::<u16>().ok())
                    .unwrap_or(1514);
                return Some(if address.contains(':') {
                    format!("[{address}]:{port}")
                } else {
                    format!("{address}:{port}")
                });
            }
        }
        rest = after;
    }
    None
}

fn element<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim())
}

/// A Windows Installer product code: `{8-4-4-4-12}` hex digits in braces.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_product_code(code: &str) -> bool {
    let Some(inner) = code.strip_prefix('{').and_then(|c| c.strip_suffix('}')) else {
        return false;
    };
    let parts: Vec<&str> = inner.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

// ---- client.keys

/// An agent id as Wazuh 4.x gives them.
pub fn is_agent_id(id: &str) -> bool {
    (3..=9).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// An agent name Wazuh takes.
pub fn is_agent_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// An enrolment key: 64 hex digits.
pub fn is_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The line of `client.keys` for an agent NeoDesk registered:
/// `<id> <name> any <key>` and a line break.
pub fn keys_line(id: &str, name: &str, key: &str) -> Result<String, Invalid> {
    if !is_agent_id(id) {
        return Err(Invalid("enrolment.agent_id"));
    }
    if !is_agent_name(name) {
        return Err(Invalid("enrolment.agent_name"));
    }
    if !is_key(key) {
        return Err(Invalid("enrolment.key"));
    }
    Ok(format!("{id} {name} any {key}\n"))
}

/// How many bytes of `client.keys` the client reads: its first line,
/// which is all an agent's file holds.
pub const KEYS_LINE_MAX: usize = 4096;

/// The fields of `client.keys` NeoDesk uses: the agent id of the first
/// line, when it is one Wazuh gives, and where in `bytes` that line's key
/// is, when it is 64 hex digits. The caller hashes the key and wipes
/// `bytes`; nothing of the key is copied here.
pub fn keys_fields(bytes: &[u8]) -> (Option<String>, Option<std::ops::Range<usize>>) {
    let line = &bytes[..bytes
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(bytes.len())];
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut fields = Vec::with_capacity(4);
    let mut from = 0;
    for (at, &b) in line.iter().enumerate() {
        if b == b' ' {
            fields.push(from..at);
            from = at + 1;
            if fields.len() == 4 {
                break;
            }
        }
    }
    if fields.len() < 4 {
        fields.push(from..line.len());
    }
    let id = fields
        .first()
        .and_then(|r| std::str::from_utf8(&line[r.clone()]).ok())
        .filter(|id| is_agent_id(id))
        .map(str::to_owned);
    let key = match fields.get(3) {
        Some(r)
            if fields.len() == 4
                && r.end == line.len()
                && r.len() == 64
                && line[r.clone()].iter().all(u8::is_ascii_hexdigit) =>
        {
            Some(r.clone())
        }
        _ => None,
    };
    (id, key)
}

/// A key fingerprint as the report carries it: 64 lower-case hex digits.
pub fn is_fingerprint(fp: &str) -> bool {
    fp.len() == 64
        && fp
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ---- the agent's state file and versions

/// What the agent's state file says.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct State {
    pub status: String,
    pub last_keepalive: String,
    pub last_ack: String,
}

/// Reads `key='value'` lines of `wazuh-agentd.state`. Only the three
/// values NeoDesk shows are kept; each must look like what the agent
/// writes, or it is left empty.
pub fn parse_state(text: &str) -> State {
    let mut state = State::default();
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('\'');
        match key.trim() {
            "status" if matches!(value, "pending" | "connected" | "disconnected") => {
                state.status = value.to_owned()
            }
            "last_keepalive" if is_state_time(value) => state.last_keepalive = value.to_owned(),
            "last_ack" if is_state_time(value) => state.last_ack = value.to_owned(),
            _ => {}
        }
    }
    state
}

/// `YYYY-MM-DD hh:mm:ss`, as the agent writes its times.
pub fn is_state_time(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 19
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b' ',
            13 | 16 => *c == b':',
            _ => c.is_ascii_digit(),
        })
}

/// A version `X.Y.Z`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// `X.Y.Z`, also `vX.Y.Z` and `Wazuh vX.Y.Z`.
pub fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let text = text.strip_prefix("Wazuh ").unwrap_or(text);
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.');
    let mut next = || -> Option<u32> {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 4 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let version = Version(next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// The version of `VERSION.json` (4.12 and later): its `"version"`
/// member.
pub fn version_of_json(text: &str) -> Option<Version> {
    let at = text.find("\"version\"")? + "\"version\"".len();
    let rest = text[at..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    parse_version(&rest[..rest.find('"')?])
}

/// The version of the `VERSION="v4.10.5"` line of `bin/wazuh-control`
/// (Linux agents before 4.12).
pub fn version_of_control(text: &str) -> Option<Version> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("VERSION="))
        .and_then(|value| parse_version(value.trim().trim_matches('"')))
}

/// The version of the `VERSION` file of Windows agents before 4.12
/// (`v4.10.5`).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn version_of_file(text: &str) -> Option<Version> {
    parse_version(text.lines().next()?)
}

/// `value` cut to `max` characters, for texts in a result.
pub fn cut(value: &str, max: usize) -> String {
    let mut out = String::new();
    for (n, c) in value.chars().enumerate() {
        if n == max {
            let _ = write!(out, "…");
            break;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const STOCK_LINUX: &str = "<!--\n  Wazuh - Agent - Default configuration for debian 12\n-->\n\n<ossec_config>\n  <client>\n    <server>\n      <address>10.219.0.10</address>\n      <port>1514</port>\n      <protocol>tcp</protocol>\n    </server>\n  </client>\n</ossec_config>\n";

    /// with_block taking any block it finds, under the read limit.
    fn wb(conf: &str, block: &Block) -> Result<Option<String>, Invalid> {
        with_block(conf, block, |_| Ok(()), 1 << 20).map(|(text, _)| text)
    }

    fn block() -> Block {
        Block {
            address: "wazuh.example.com".to_owned(),
            port: 1514,
            protocol: "tcp".to_owned(),
            server: true,
            labels: [
                "123456789".to_owned(),
                "https://desk.example.com/devices?open=123456789".to_owned(),
                "org-1".to_owned(),
            ],
            audit_file: Some("/var/lib/neodesk-audit/device-audit.json".to_owned()),
            policy: None,
        }
    }

    #[test]
    fn the_block_goes_after_the_rest_and_a_second_run_changes_nothing() {
        let once = wb(STOCK_LINUX, &block()).unwrap().expect("a change");
        assert!(once.starts_with(STOCK_LINUX), "the stock part changed");
        assert!(once.ends_with(&format!("{END}\n")));
        assert_eq!(once.matches(BEGIN).count(), 1);
        assert!(once.contains("<label key=\"neodesk.device_id\">123456789</label>"));
        assert!(once.contains("<location>/var/lib/neodesk-audit/device-audit.json</location>"));
        assert!(once.contains("<log_format>json</log_format>"));
        assert!(once.contains("<only-future-events>no</only-future-events>"));
        assert!(once.contains("<enabled>no</enabled>"));
        assert_eq!(wb(&once, &block()).unwrap(), None, "a second run wrote");
    }

    #[test]
    fn a_changed_block_is_replaced_as_a_whole_and_the_rest_stays() {
        let before = format!("{STOCK_LINUX}\n<!-- the admin's own -->\n");
        let once = wb(&before, &block()).unwrap().unwrap();
        // The admin adds something after the block
        let edited = format!("{once}<ossec_config><syscheck/></ossec_config>\n");
        let mut other = block();
        other.address = "10.0.0.9".to_owned();
        other.labels[2] = String::new();
        other.audit_file = None;
        let twice = wb(&edited, &other).unwrap().unwrap();
        let (start, end) = find_block(&twice).unwrap().unwrap();
        assert_eq!(
            &twice[..start],
            &edited[..find_block(&edited).unwrap().unwrap().0]
        );
        assert_eq!(&twice[end..], "<ossec_config><syscheck/></ossec_config>\n");
        let inside = &twice[start..end];
        assert!(inside.contains("<address>10.0.0.9</address>"));
        assert!(!inside.contains("wazuh.example.com"));
        assert!(!inside.contains("neodesk.org"), "an empty label stays out");
        assert!(!inside.contains("<localfile>"));
        assert_eq!(twice.matches(BEGIN).count(), 1);
    }

    #[test]
    fn crlf_files_get_a_crlf_block() {
        let windows = STOCK_LINUX.replace('\n', "\r\n");
        let out = wb(&windows, &block()).unwrap().unwrap();
        assert!(
            !out.replace("\r\n", "").contains('\n'),
            "a bare LF in a CRLF file"
        );
        assert_eq!(wb(&out, &block()).unwrap(), None);
    }

    #[test]
    fn a_damaged_block_is_not_guessed_at() {
        let once = wb(STOCK_LINUX, &block()).unwrap().unwrap();
        let no_end = once.replace(END, "");
        assert_eq!(wb(&no_end, &block()), Err(Invalid("block_damaged")));
        let two = format!("{once}{once}");
        assert_eq!(wb(&two, &block()), Err(Invalid("block_damaged")));
        let no_begin = once.replace(BEGIN, "");
        assert_eq!(wb(&no_begin, &block()), Err(Invalid("block_damaged")));
    }

    #[test]
    fn a_marker_inside_a_comment_or_cdata_is_text() {
        let once = wb(STOCK_LINUX, &block()).unwrap().unwrap();
        // Markers someone put into a comment or CDATA are no block. A
        // comment ends at the first "-->", the marker's own (XML comments
        // don't nest), so the marker is that comment's text
        for wrapped in [
            format!("<!--\n{BEGIN}\n-->\n"),
            format!("<!-- x\n{END}\n"),
            format!("<ossec_config><x><![CDATA[\n{BEGIN}\n{END}\n]]></x></ossec_config>\n"),
            format!("<!-- unclosed\n{BEGIN}\n"),
        ] {
            let conf = format!("{STOCK_LINUX}{wrapped}");
            assert_eq!(find_block(&conf), Ok(None), "{wrapped}");
            let out = wb(&conf, &block()).unwrap().unwrap();
            assert!(out.starts_with(&conf), "{wrapped}: something was replaced");
        }
        // ...and don't break the real block either
        let conf = format!("<!-- {END} -->\n{once}<![CDATA[\n{BEGIN}\n]]>\n");
        let (start, end) = find_block(&conf).unwrap().unwrap();
        assert_eq!(&conf[start..end], &once[STOCK_LINUX.len() + 1..]);
        // A line that only starts like a marker is no marker
        let near = format!("{STOCK_LINUX}<!-- NeoDesk begin -->\n<!-- NeoDesk end --> <x/>\n");
        assert_eq!(find_block(&near), Ok(None));
        // Indented markers are markers
        let indented = once
            .replace(BEGIN, &format!("  {BEGIN}"))
            .replace(END, &format!("\t{END}"));
        assert!(find_block(&indented).unwrap().is_some());
    }

    #[test]
    fn nothing_after_the_end_line_is_consumed() {
        let once = wb(STOCK_LINUX, &block()).unwrap().unwrap();
        let tail = "<ossec_config><syscheck/></ossec_config>\n";
        let edited = format!("{once}{tail}");
        let mut other = block();
        other.port = 1515;
        let out = wb(&edited, &other).unwrap().unwrap();
        assert!(out.ends_with(&format!("{END}\n{tail}")), "{out}");
        assert!(out.starts_with(STOCK_LINUX));
    }

    #[test]
    fn markers_out_of_order_are_refused() {
        let once = wb(STOCK_LINUX, &block()).unwrap().unwrap();
        let block_text = &once[STOCK_LINUX.len() + 1..];
        let cases = [
            format!("{STOCK_LINUX}{END}\n{block_text}"),
            format!("{STOCK_LINUX}{BEGIN}\n{block_text}"),
            format!("{once}{BEGIN}\n"),
            format!("{once}{END}\n"),
        ];
        for conf in cases {
            assert_eq!(find_block(&conf), Err(Invalid("block_damaged")), "{conf}");
        }
    }

    #[test]
    fn markup_and_bad_addresses_never_reach_the_file() {
        for label in [
            "a<b",
            "x&y",
            "\"q\"",
            "it's",
            "line\nbreak",
            "</label><localfile>",
        ] {
            let mut b = block();
            b.labels[2] = label.to_owned();
            assert_eq!(wb(STOCK_LINUX, &b), Err(Invalid("labels")), "{label:?}");
        }
        let mut long = block();
        long.labels[0] = "x".repeat(257);
        assert!(wb(STOCK_LINUX, &long).is_err());
        for address in [
            "",
            "wazuh example",
            "a..b",
            "-bad.example",
            "x</address>",
            "host:1514",
            "[::1]",
        ] {
            let mut b = block();
            b.address = address.to_owned();
            assert_eq!(
                wb(STOCK_LINUX, &b),
                Err(Invalid("manager.address")),
                "{address:?}"
            );
        }
        for address in ["10.0.0.1", "fd00::5", "wazuh-1.lan", "wazuh."] {
            let mut b = block();
            b.address = address.to_owned();
            assert!(wb(STOCK_LINUX, &b).is_ok(), "{address:?}");
        }
        let mut b = block();
        b.audit_file = Some("relative/path.json".to_owned());
        assert_eq!(wb(STOCK_LINUX, &b), Err(Invalid("audit_file")));
        b.audit_file = Some("C:\\Program Files\\NeoDesk Audit\\device-audit.json".to_owned());
        assert!(wb(STOCK_LINUX, &b).is_ok());
        assert_eq!(xml_escape("<a&b>\"'"), "&lt;a&amp;b&gt;&quot;&apos;");
    }

    #[test]
    fn the_manager_comes_from_the_block_first() {
        let once = wb(STOCK_LINUX, &block()).unwrap().unwrap();
        assert_eq!(manager_of(STOCK_LINUX).as_deref(), Some("10.219.0.10:1514"));
        assert_eq!(manager_of(&once).as_deref(), Some("wazuh.example.com:1514"));
        let mut v6 = block();
        v6.address = "fd00::5".to_owned();
        v6.port = 1515;
        let out = wb(STOCK_LINUX, &v6).unwrap().unwrap();
        assert_eq!(manager_of(&out).as_deref(), Some("[fd00::5]:1515"));
        // A server in a comment is none
        let old = "<!-- <server><address>10.0.0.9</address></server> -->\n";
        assert_eq!(
            manager_of(&format!("{old}{STOCK_LINUX}")).as_deref(),
            Some("10.219.0.10:1514")
        );
        // The installer's placeholder is no address
        assert_eq!(
            manager_of(
                "<ossec_config><client><server><address>MANAGER_IP</address></server></client>"
            ),
            None
        );
    }

    #[test]
    fn a_managed_agents_block_keeps_its_manager_and_names_the_policy() {
        let mut b = block();
        b.server = false;
        b.policy = Some("/var/ossec/etc/neodesk-client.yml".to_owned());
        let once = wb(STOCK_LINUX, &b).unwrap().unwrap();
        let (start, end) = find_block(&once).unwrap().unwrap();
        let inside = &once[start..end];
        assert!(!inside.contains("<server>"), "{inside}");
        assert!(!inside.contains("wazuh.example.com"), "{inside}");
        assert!(
            inside.contains("<enrollment>\n      <enabled>no</enabled>"),
            "{inside}"
        );
        assert!(
            inside.contains(
                "<sca>\n    <policies>\n      <policy>/var/ossec/etc/neodesk-client.yml</policy>"
            ),
            "{inside}"
        );
        assert!(single_element(inside));
        // The agent's own server is the one reported
        assert_eq!(manager_of(&once).as_deref(), Some("10.219.0.10:1514"));
        assert_eq!(wb(&once, &b).unwrap(), None, "a second run wrote");
        // An install's block names its manager and no policy by default
        assert!(!block().render("\n").contains("<sca>"));
        for bad in ["relative.yml", "/x/<p>.yml", "/x/a\nb.yml"] {
            b.policy = Some(bad.to_owned());
            assert_eq!(wb(STOCK_LINUX, &b), Err(Invalid("sca_policy")), "{bad:?}");
        }
        b.policy = Some("C:\\Program Files (x86)\\ossec-agent\\neodesk-client.yml".to_owned());
        assert!(wb(STOCK_LINUX, &b).is_ok());
    }

    #[test]
    fn only_neodesks_own_policy_names_are_taken() {
        for good in ["neodesk.yml", "neodesk-client.yml", "neodesk_a-1.yml"] {
            assert!(is_policy_name(good), "{good}");
        }
        for bad in [
            "ossec.conf",
            "client.keys",
            "neodesk-client.yaml",
            "neodesk-Client.yml",
            "neodesk/../ossec.conf.yml",
            "neodesk-client.yml.yml",
            "../neodesk.yml",
            "xneodesk.yml",
            "neodesk client.yml",
        ] {
            assert!(!is_policy_name(bad), "{bad}");
        }
        assert!(is_policy_name(&format!("neodesk{}.yml", "a".repeat(56))));
        assert!(!is_policy_name(&format!("neodesk{}.yml", "a".repeat(57))));
    }

    #[test]
    fn the_managers_an_agent_really_uses_are_read_from_its_configuration() {
        // The stock part names an address, a port and UDP the job doesn't
        let conf = "<ossec_config>\n  <client>\n    <server>\n      <address>10.0.0.7</address>\n      <port>1515</port>\n      <protocol>UDP</protocol>\n    </server>\n    <server>\n      <address>wazuh-2.lan</address>\n    </server>\n  </client>\n</ossec_config>\n";
        let mut b = block();
        b.server = false;
        let managed = wb(conf, &b).unwrap().unwrap();
        assert_eq!(
            servers_of(&managed),
            vec![
                Server {
                    address: "10.0.0.7".to_owned(),
                    port: 1515,
                    udp: true
                },
                Server {
                    address: "wazuh-2.lan".to_owned(),
                    port: 1514,
                    udp: false
                },
            ]
        );
        // None at all, the installer's placeholder, a commented-out one,
        // one in CDATA, a bad port or protocol: no manager
        for none in [
            STOCK_LINUX.replace("10.219.0.10", "MANAGER_IP"),
            "<ossec_config><client><!-- <server><address>10.0.0.9</address></server> --></client></ossec_config>".to_owned(),
            "<ossec_config><x><![CDATA[<server><address>10.0.0.9</address></server>]]></x></ossec_config>".to_owned(),
            "<ossec_config><client><server><address>10.0.0.9</address><port>0</port></server></client></ossec_config>".to_owned(),
            "<ossec_config><client><server><address>10.0.0.9</address><protocol>sctp</protocol></server></client></ossec_config>".to_owned(),
            "<ossec_config><client><server><address>a b;c</address></server></client></ossec_config>".to_owned(),
            "<ossec_config></ossec_config>".to_owned(),
        ] {
            assert_eq!(servers_of(&none), vec![], "{none}");
        }
        // All of them in the file's order, the same one once
        let many: String = (1..=6)
            .map(|n| format!("<server><address>10.0.0.{n}</address></server><server><address>10.0.0.{n}</address></server>"))
            .collect();
        let got = servers_of(&format!(
            "<ossec_config><client>{many}</client></ossec_config>"
        ));
        assert_eq!(got.len(), 6);
        assert_eq!(got[3].address, "10.0.0.4");
        // A name with a trailing dot is recorded without it, as the
        // isolation can open it
        let dotted = servers_of(
            "<ossec_config><client><server><address>wazuh.example.com.</address></server></client></ossec_config>",
        );
        assert_eq!(dotted[0].address, "wazuh.example.com");
    }

    #[test]
    fn only_a_product_code_goes_to_the_uninstaller() {
        assert!(is_product_code("{0D2E8E5F-8C2A-4C5B-9E7D-1A2B3C4D5E6F}"));
        for bad in [
            "0D2E8E5F-8C2A-4C5B-9E7D-1A2B3C4D5E6F",
            "{0D2E8E5F-8C2A-4C5B-9E7D-1A2B3C4D5E6}",
            "{0D2E8E5F-8C2A-4C5B-9E7D-1A2B3C4D5E6G}",
            "{0D2E8E5F-8C2A-4C5B-9E7D1A2B-3C4D5E6F}",
            "{0D2E8E5F-8C2A-4C5B-9E7D-1A2B3C4D5E6F} /i x",
            "/i x.msi",
            "",
        ] {
            assert!(!is_product_code(bad), "{bad}");
        }
    }

    #[test]
    fn the_keys_line_takes_only_valid_values() {
        let key = "0123456789abcdef".repeat(4);
        assert_eq!(
            keys_line("017", "pc-01-123456789", &key).unwrap(),
            format!("017 pc-01-123456789 any {key}\n")
        );
        assert!(keys_line("17", "pc", &key).is_err());
        assert!(keys_line("0170000000", "pc", &key).is_err());
        assert!(keys_line("017", "pc 01", &key).is_err());
        assert!(keys_line("017", "pc\n002 x any y", &key).is_err());
        assert!(keys_line("017", "pc", &key[..63]).is_err());
        assert!(keys_line("017", "pc", &format!("{}g", &key[..63])).is_err());
    }

    #[test]
    fn the_keys_line_gives_the_id_and_where_the_key_is() {
        let key = "0123456789abcdef".repeat(4);
        let line = format!("017 pc-01-123456789 any {key}\n");
        let (id, at) = keys_fields(line.as_bytes());
        assert_eq!(id.as_deref(), Some("017"));
        assert_eq!(&line.as_bytes()[at.unwrap()], key.as_bytes());
        let crlf = format!("123456789 x any {key}\r\nmore");
        let (id, at) = keys_fields(crlf.as_bytes());
        assert_eq!(id.as_deref(), Some("123456789"));
        assert_eq!(&crlf.as_bytes()[at.unwrap()], key.as_bytes());
        // A key that isn't 64 hex digits, or more fields after it
        for bad in [
            format!("017 x any {}", &key[..63]),
            format!("017 x any {}g", &key[..63]),
            format!("017 x any {key} extra"),
            format!("017 x {key}"),
        ] {
            assert_eq!(keys_fields(bad.as_bytes()).1, None, "{bad}");
        }
        assert_eq!(keys_fields(b"1234567890 x any k").0, None);
        assert_eq!(keys_fields(b"").0, None);
        assert_eq!(keys_fields(b"abc x any k").0, None);
        assert_eq!(keys_fields(b"01 x any k").0, None);
        assert!(is_fingerprint(&"0a".repeat(32)));
        assert!(!is_fingerprint(&"0A".repeat(32)));
        assert!(!is_fingerprint(&"0a".repeat(31)));
    }

    #[test]
    fn state_files_of_both_versions_parse() {
        let linux_414 = include_str!("testdata/linux-4.14.11/wazuh-agentd.state");
        let linux_410 = include_str!("testdata/linux-4.10.5/wazuh-agentd.state");
        let s = parse_state(linux_414);
        assert_eq!(s.status, "connected");
        assert_eq!(
            s.last_keepalive, "",
            "4.14.11 leaves it empty while connected"
        );
        assert_eq!(s.last_ack, "2026-12-06 20:30:44");
        let s = parse_state(linux_410);
        assert_eq!(s.status, "connected");
        assert_eq!(s.last_keepalive, "2026-12-06 20:31:28");
        assert_eq!(
            parse_state("status='hacked'\nlast_ack='now; rm'\n"),
            State::default()
        );
    }

    #[test]
    fn versions_of_every_source() {
        assert_eq!(
            version_of_json(include_str!("testdata/linux-4.14.11/VERSION.json")),
            Some(Version(4, 14, 11))
        );
        assert_eq!(
            version_of_json(include_str!("testdata/windows-4.14.11/VERSION.json")),
            Some(Version(4, 14, 11))
        );
        assert_eq!(
            version_of_control(include_str!("testdata/linux-4.10.5/wazuh-control.head")),
            Some(Version(4, 10, 5))
        );
        assert_eq!(
            version_of_file(include_str!("testdata/windows-4.10.5/VERSION")),
            Some(Version(4, 10, 5))
        );
        assert_eq!(parse_version("Wazuh v4.14.11"), Some(Version(4, 14, 11)));
        assert_eq!(parse_version("4.14"), None);
        assert_eq!(parse_version("4.14.11.1"), None);
        assert_eq!(parse_version("4.x.1"), None);
        assert!(Version(4, 10, 5) < Version(4, 14, 11));
        assert!(Version(4, 9, 99) < Version(4, 10, 0));
    }

    #[test]
    fn any_utf8_around_and_inside_the_block_is_scanned_safely() {
        let once = wb(STOCK_LINUX, &block()).unwrap().unwrap();
        let (start, end) = find_block(&once).unwrap().unwrap();
        // A multibyte character before, inside (in a comment of the
        // block) and after the block, at every offset of a line
        let inside = once[start..end].replacen(
            "<ossec_config>",
            "<ossec_config>\n  <!-- Grüße, 日本 -->",
            1,
        );
        let conf = format!("<!-- é -->ü日\n{}{inside}ß after 日本\n", &once[..start]);
        let (s2, e2) = find_block(&conf).unwrap().unwrap();
        assert!(conf[s2..e2].starts_with(BEGIN) && conf[s2..e2].contains("日本"));
        let out = wb(&conf, &block()).unwrap().unwrap();
        assert!(out.ends_with("ß after 日本\n") && out.starts_with("<!-- é -->ü日\n"));
        for cut in 0..conf.len() {
            if conf.is_char_boundary(cut) {
                let _ = find_block(&conf[..cut]);
            }
        }
    }

    #[test]
    fn a_result_over_the_read_limit_is_refused() {
        let big = format!("{STOCK_LINUX}<!-- {} -->\n", "x".repeat(4000));
        let limit = big.len() + 100;
        assert_eq!(
            with_block(&big, &block(), |_| Ok(()), limit),
            Err(Invalid("too_large"))
        );
        assert!(with_block(&big, &block(), |_| Ok(()), limit + 2000).is_ok());
    }

    #[test]
    fn the_block_found_is_handed_over_before_anything_is_written() {
        let once = wb(STOCK_LINUX, &block()).unwrap().unwrap();
        let mut seen = None;
        let (_, text) = with_block(
            &once,
            &block(),
            |b| {
                seen = b.map(str::to_owned);
                Ok(())
            },
            1 << 20,
        )
        .unwrap();
        let (start, end) = find_block(&once).unwrap().unwrap();
        assert_eq!(seen.as_deref(), Some(&once[start..end]));
        assert_eq!(text, &once[start..end]);
        assert_eq!(
            with_block(&once, &block(), |_| Err(Invalid("block_changed")), 1 << 20),
            Err(Invalid("block_changed"))
        );
        let mut none = Some(String::new());
        with_block(
            STOCK_LINUX,
            &block(),
            |b| {
                none = b.map(str::to_owned);
                Ok(())
            },
            1 << 20,
        )
        .unwrap();
        assert_eq!(none, None);
    }

    #[test]
    fn only_one_element_between_the_markers_is_neodesks() {
        let text = block().render("\n");
        assert!(single_element(&text));
        assert!(single_element(&block().render("\r\n")));
        let commented = text.replacen("<ossec_config>", "<!-- c -->\n<ossec_config>", 1);
        assert!(single_element(&commented));
        for bad in [
            text.replacen(
                "</ossec_config>",
                "</ossec_config>\n<ossec_config></ossec_config>",
                1,
            ),
            text.replacen("<ossec_config>", "<other/>\n<ossec_config>", 1),
            text.replacen("</ossec_config>", "</ossec_config>\ntext", 1),
            text.replacen("  <client>", "  <ossec_config>", 1),
            text.replacen("  <client>", "  <![CDATA[x]]>\n  <client>", 1),
            text.replacen(END, "", 1),
        ] {
            assert!(!single_element(&bad), "{bad}");
        }
    }
}
