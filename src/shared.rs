//! Ownership and byte ranges in the shared provider files. No prompt or settings value is reported.

use crate::model::{Provider, is_session_id};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fmt,
    io::{self, BufRead, BufReader, Read},
    ops::Range,
};

#[cfg(any(target_os = "linux", test))]
use std::{io::Write, path::Path};

const LIMIT: usize = 8 * 1024 * 1024;
const MAX_RECORDS: usize = 1_000_000;
pub(crate) type Fingerprint = [u8; 32];

pub(crate) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unrecognized, ambiguous or oversized provider data",
    )
}

/// An object with unique decoded member names. Borrow raw values so the exact bytes survive.
struct Fields<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Fields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object with unique keys")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut seen = BTreeSet::new();
                let mut fields = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, &RawValue>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate key"));
                    }
                    fields.push((key, value));
                }
                Ok(Fields(fields))
            }
        }
        de.deserialize_map(Object)
    }
}

fn fields(raw: &str) -> io::Result<Fields<'_>> {
    serde_json::from_str(raw).map_err(|_| invalid())
}

fn unique_nested(raw: &RawValue, depth: usize) -> io::Result<()> {
    if depth == 64 {
        return Err(invalid());
    }
    match raw.get().as_bytes()[0] {
        b'{' => {
            for (_, value) in fields(raw.get())?.0 {
                unique_nested(value, depth + 1)?;
            }
        }
        b'[' => {
            let values: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(|_| invalid())?;
            for value in values {
                unique_nested(value, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn string(raw: &RawValue) -> io::Result<String> {
    serde_json::from_str(raw.get()).map_err(|_| invalid())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Jsonl {
    ClaudeHistory,
    CodexHistory,
    CodexIndex,
}

pub(crate) fn history(provider: Provider) -> Jsonl {
    match provider {
        Provider::Claude => Jsonl::ClaudeHistory,
        Provider::Codex => Jsonl::CodexHistory,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub id: Option<String>,
    pub bytes: Fingerprint,
}

impl Jsonl {
    fn owner(self, line: &[u8]) -> io::Result<(Option<String>, Option<String>)> {
        if line
            .iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            return Ok((None, None));
        }
        let row = fields(str::from_utf8(line).map_err(|_| invalid())?)?;
        let key = match self {
            Self::ClaudeHistory => "sessionId",
            Self::CodexHistory => "session_id",
            Self::CodexIndex => "id",
        };
        let mut id = None;
        let mut project = None;
        let mut shape = 0;
        for (name, value) in row.0 {
            match name.as_str() {
                "sessionId" | "session_id" | "id" => {
                    if name != key {
                        return Err(invalid());
                    }
                    let candidate = string(value)?;
                    if !is_session_id(&candidate) {
                        return Err(invalid());
                    }
                    id = Some(candidate);
                }
                "project" if self == Self::ClaudeHistory => project = Some(string(value)?),
                "display" if self == Self::ClaudeHistory => {
                    string(value)?;
                    shape |= 1;
                }
                "text" if self == Self::CodexHistory => {
                    string(value)?;
                    shape |= 1;
                }
                "thread_name" if self == Self::CodexIndex => {
                    string(value)?;
                    shape |= 1;
                }
                "ts" if self == Self::CodexHistory => {
                    serde_json::from_str::<i64>(value.get()).map_err(|_| invalid())?;
                    shape |= 2;
                }
                "timestamp" if self == Self::ClaudeHistory => {
                    serde_json::from_str::<i64>(value.get()).map_err(|_| invalid())?;
                    shape |= 2;
                }
                "updated_at" if self == Self::CodexIndex => {
                    string(value)?;
                    shape |= 2;
                }
                _ => {}
            }
        }
        if shape != 3 || (id.is_none() && self != Self::ClaudeHistory) {
            return Err(invalid());
        }
        Ok((id, project))
    }

    pub(crate) fn scan(
        self,
        input: &mut dyn Read,
        mut each: impl FnMut(Option<String>, Option<String>, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut input = BufReader::new(input);
        let mut line = Vec::new();
        for _ in 0..MAX_RECORDS {
            line.clear();
            if (&mut input)
                .take(LIMIT as u64 + 1)
                .read_until(b'\n', &mut line)?
                == 0
            {
                return Ok(());
            }
            if line.len() > LIMIT {
                return Err(invalid());
            }
            let (id, project) = self.owner(&line)?;
            each(id, project, &line)?;
        }
        Err(invalid())
    }

    pub(crate) fn records(self, input: &mut dyn Read) -> io::Result<Vec<Record>> {
        let mut records = Vec::new();
        self.scan(input, |id, _, line| {
            records.push(Record {
                id,
                bytes: Sha256::digest(line).into(),
            });
            Ok(())
        })?;
        Ok(records)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn remove(
        self,
        input: &mut dyn Read,
        output: &mut dyn Write,
        remove: impl Fn(&str) -> bool,
    ) -> io::Result<()> {
        self.scan(input, |id, _, line| {
            if !id.as_deref().is_some_and(&remove) {
                output.write_all(line)?;
            }
            Ok(())
        })
    }
}

pub(crate) fn config_bytes(input: &mut dyn Read) -> io::Result<String> {
    let mut text = String::new();
    input
        .take(LIMIT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| invalid())?;
    if text.len() > LIMIT {
        return Err(invalid());
    }
    Ok(text)
}

pub(crate) struct Project<'a> {
    pub key: String,
    pub last: Option<String>,
    #[cfg_attr(all(windows, not(test)), allow(dead_code))]
    span: Option<Range<usize>>,
    fields: Fields<'a>,
    pub fingerprint: Fingerprint,
}

fn skip_space(text: &str, at: usize) -> usize {
    at + text[at..].len() - text[at..].trim_start_matches([' ', '\r', '\n', '\t']).len()
}

/// The offsets are into the original text. A preceding comma is preferred so a following
/// property's indentation remains untouched. The first member takes its following comma.
fn member_span(object: &str, previous: Option<usize>, end: usize) -> Range<usize> {
    if let Some(previous) = previous {
        skip_space(object, previous)..end
    } else {
        let start = skip_space(object, 1);
        let next = skip_space(object, end);
        start..if object.as_bytes()[next] == b',' {
            next + 1
        } else {
            end
        }
    }
}

pub(crate) fn projects(text: &str) -> io::Result<Vec<Project<'_>>> {
    let top = fields(text)?;
    for (_, raw) in &top.0 {
        unique_nested(raw, 0)?;
    }
    let Some((_, raw)) = top.0.into_iter().find(|(key, _)| key == "projects") else {
        return Ok(Vec::new());
    };
    fields(raw.get())?
        .0
        .into_iter()
        .map(|(key, raw)| {
            let entry = raw.get();
            let entry_fields = fields(entry)?;
            let base = entry.as_ptr() as usize - text.as_ptr() as usize;
            let mut previous = None;
            let mut last = None;
            let mut span = None;
            for (name, value) in &entry_fields.0 {
                let raw = value.get();
                let end = raw.as_ptr() as usize - entry.as_ptr() as usize + raw.len();
                if name == "lastSessionId" {
                    if value.get() == "null" {
                        previous = Some(end);
                        continue;
                    }
                    let id = string(value)?;
                    if !is_session_id(&id) {
                        return Err(invalid());
                    }
                    last = Some(id);
                    let range = member_span(entry, previous, end);
                    span = Some((base + range.start)..(base + range.end));
                }
                previous = Some(end);
            }
            Ok(Project {
                key,
                last,
                span,
                fields: entry_fields,
                fingerprint: Sha256::digest(entry.as_bytes()).into(),
            })
        })
        .collect()
}

impl Project<'_> {
    /// Whole-entry removal is limited to the scalar usage/settings fields seen in the
    /// tested provider and empty containers. Any unknown field protects the entry.
    pub(crate) fn can_purge(&self) -> bool {
        self.fields.0.iter().all(|(key, value)| {
            let raw = value.get();
            match key.as_str() {
                "lastSessionId" => self.last.is_some(),
                "hasTrustDialogAccepted"
                | "hasCompletedProjectOnboarding"
                | "hasClaudeMdExternalIncludesApproved"
                | "hasClaudeMdExternalIncludesWarningShown"
                | "hasUsedExamples" => matches!(raw, "true" | "false"),
                "lastCost"
                | "lastAPIDuration"
                | "lastAPIDurationWithoutRetries"
                | "lastToolDuration"
                | "lastDuration"
                | "lastLinesAdded"
                | "lastLinesRemoved"
                | "lastTotalInputTokens"
                | "lastTotalOutputTokens"
                | "lastTotalCacheCreationInputTokens"
                | "lastTotalCacheReadInputTokens"
                | "lastTotalWebSearchRequests"
                | "lastFpsAverage"
                | "lastFpsLow1Pct"
                | "projectOnboardingSeenCount" => serde_json::from_str::<f64>(raw).is_ok(),
                "allowedTools"
                | "mcpContextUris"
                | "enabledMcpjsonServers"
                | "disabledMcpjsonServers" => {
                    serde_json::from_str::<Vec<&RawValue>>(raw).is_ok_and(|v| v.is_empty())
                }
                "mcpServers" => fields(raw).is_ok_and(|f| f.0.is_empty()),
                _ => false,
            }
        })
    }
}

/// Rewrites only the exact key and scalar witnessed at preview. Other projects, or other
/// fields in the same project, are never reserialized.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn without_pointers(
    text: &str,
    targets: impl Fn(&str, &str) -> bool,
) -> io::Result<(String, usize)> {
    let mut ranges = Vec::new();
    for project in projects(text)? {
        if let (Some(id), Some(range)) = (project.last, project.span)
            && Path::new(&project.key).is_absolute()
            && targets(&project.key, &id)
        {
            ranges.push(range);
        }
    }
    let count = ranges.len();
    let mut staged = text.to_owned();
    for range in ranges.into_iter().rev() {
        staged.replace_range(range, "");
    }
    projects(&staged)?;
    Ok((staged, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::{A, B};

    #[test]
    fn filtering_preserves_exact_surviving_bytes_in_all_three_formats() {
        for (kind, name, fields) in [
            (
                Jsonl::ClaudeHistory,
                "sessionId",
                r#""timestamp":1,"display":"synthetic","project":"/other""#,
            ),
            (
                Jsonl::CodexHistory,
                "session_id",
                r#""ts":1,"text":"synthetic""#,
            ),
            (
                Jsonl::CodexIndex,
                "id",
                r#""updated_at":"time","thread_name":"synthetic""#,
            ),
        ] {
            let keep = format!(
                "  {{ \"{name}\":\"{B}\", {fields}, \"nested\":{{ \"{name}\": \"{A}\" }} }}\r\n"
            );
            let remove = format!("{{\"{name}\":\"{A}\",{fields}}}");
            let last = keep.trim_end();
            let bytes = format!("{remove}\r\n{keep}\n{keep}{remove}\n{last}");
            let mut stage = Vec::new();
            kind.remove(&mut bytes.as_bytes(), &mut stage, |id| id == A)
                .unwrap();
            assert_eq!(stage, format!("{keep}\n{keep}{last}").into_bytes());
        }
    }

    #[test]
    fn ambiguous_records_fail_without_a_publishable_result() {
        for line in [
            format!(r#"{{"session_id":"{A}","session\u005fid":"{A}","ts":1,"text":"test"}}"#),
            format!(r#"{{"session_id":"{A}","id":"{B}","ts":1,"text":"test"}}"#),
            format!(r#"{{"nested":{{"session_id":"{A}"}},"ts":1,"text":"test"}}"#),
            format!(r#"{{"session_id":"{A}","ts":1,"text":"unfinished"#),
        ] {
            assert!(Jsonl::CodexHistory.records(&mut line.as_bytes()).is_err());
        }
        assert!(Jsonl::CodexHistory.records(&mut &b"\xff\n"[..]).is_err());
        assert!(
            Jsonl::CodexHistory
                .records(&mut vec![b' '; LIMIT + 1].as_slice())
                .is_err()
        );
    }

    #[test]
    fn removes_only_the_pointer_in_the_exact_project_entry() {
        let pointer = format!(r#""lastSessionId" : "{A}""#);
        let other = format!(
            r#""mcpServers" : {{"fixture":{{"env":{{"NAME":"value"}}}}}}, "lastCost": 0, "copy":"{A}""#
        );
        for (entry, expected) in [
            (format!("{pointer},\r\n  {other}"), format!("\r\n  {other}")),
            (format!("{other}, {pointer}"), other.clone()),
            (pointer.clone(), String::new()),
            (
                format!("{other}, {pointer}, \"tail\": true"),
                format!("{other}, \"tail\": true"),
            ),
        ] {
            let prefix = r#"{"userID":"private","projects":{"other":{"value":true},"/exact":{"#;
            let suffix = format!(r#"}},"/EXACT":{{{pointer}}}}}}}"#);
            let input = format!("{prefix}{entry}{suffix}");
            let (staged, count) =
                without_pointers(&input, |key, id| key == "/exact" && id == A).unwrap();
            assert_eq!(count, 1);
            assert_eq!(staged, format!("{prefix}{expected}{suffix}"));
        }
        assert!(projects(r#"{"projects":{"/a":{},"\u002fa":{}}}"#).is_err());
        assert!(projects(r#"{"projects":{},"projects":{}}"#).is_err());
        assert!(projects(r#"{"projects":{"/a":{"unknown":{"a":0,"a":1}}}}"#).is_err());
        assert!(projects(r#"{"projects":{"/a":{"lastSessionId":3}}}"#).is_err());
        assert!(
            !projects(r#"{"projects":{"/a":{"mcpServers":{"x":{"env":{"TOKEN":"fixture"}}}}}}"#)
                .unwrap()[0]
                .can_purge()
        );
    }
}
