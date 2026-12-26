//! The mirror of open documents, and the positions the server sends checked against it.

use std::collections::HashMap;

use serde_json::Value;

use crate::codes;
use crate::document::{self, Document, Located};
use crate::model;
use crate::position::Encoding;

use super::{Check, text_document_uri};

#[derive(Debug, Clone)]
pub(super) struct TrackedDocument {
    pub(super) document: Document,
    pub(super) tokens: super::semantic::Tokens,
    /// The text is no longer known after a change that could not be applied.
    pub(super) lost: bool,
}

impl Check<'_> {
    pub(super) fn did_open(&mut self, params: &Value) {
        let doc = &params["textDocument"];
        let (Some(uri), Some(version), Some(text)) = (
            doc["uri"].as_str(),
            doc["version"].as_i64(),
            doc["text"].as_str(),
        ) else {
            return;
        };
        if self.protocol.documents.contains_key(uri) {
            self.error(
                codes::SYNC_ALREADY_OPEN,
                format!("{uri} is opened again without being closed"),
            );
        }
        self.protocol.documents.insert(
            uri.to_string(),
            TrackedDocument {
                document: Document {
                    version,
                    text: text.to_string(),
                },
                lost: false,
                tokens: Default::default(),
            },
        );
    }

    pub(super) fn did_change(&mut self, params: &Value) {
        let (Some(uri), Some(version)) = (
            text_document_uri(params),
            params["textDocument"]["version"].as_i64(),
        ) else {
            return;
        };
        let encoding = self.protocol.encoding.unwrap_or(Encoding::Utf16);
        let sync_kind = self
            .protocol
            .sync_registrations
            .values()
            .copied()
            .fold(self.protocol.sync_kind, i64::max);
        let Some(mut tracked) = self.protocol.documents.remove(uri) else {
            self.error(
                codes::SYNC_NOT_OPEN,
                format!("{uri} is changed without being open"),
            );
            return;
        };
        if version <= tracked.document.version {
            self.error(
                codes::SYNC_VERSION_NOT_INCREASING,
                format!(
                    "the version {version} is not greater than the previous version {}",
                    tracked.document.version
                ),
            );
        }
        tracked.tokens.changed();
        tracked.document.version = version;
        for (i, change) in params["contentChanges"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(text) = change["text"].as_str() else {
                continue;
            };
            let Some(range) = change.get("range") else {
                tracked.document.text = text.to_string();
                tracked.lost = false;
                continue;
            };
            if sync_kind != 2 {
                let message = if sync_kind == 1 {
                    format!(
                        "contentChanges/{i} has a range, but the server asked for full text (TextDocumentSyncKind.Full)"
                    )
                } else {
                    format!(
                        "contentChanges/{i} has a range, but the server did not negotiate incremental sync (syncKind {sync_kind})"
                    )
                };
                self.error(codes::SYNC_INCREMENTAL_NOT_NEGOTIATED, message);
            }
            if tracked.lost {
                continue;
            }
            let path = format!("/params/contentChanges/{i}/range");
            let before = &tracked.document.text;
            let lines = document::lines(before);
            match self.locate_range(before, &lines, encoding, range, &path, "sync") {
                Some((start, end)) => {
                    if let Some(length) = change["rangeLength"].as_u64() {
                        let units = units(&before[start..end], encoding);
                        if units != length {
                            self.warning(
                                codes::SYNC_RANGE_LENGTH_MISMATCH,
                                format!("{path}: rangeLength is {length}, but the range spans {units} code units"),
                            );
                        }
                    }
                    tracked.document.text = document::replace(before, start, end, text);
                }
                None => tracked.lost = true,
            }
        }
        self.protocol.documents.insert(uri.to_string(), tracked);
    }

    pub(super) fn did_save(&mut self, params: &Value) {
        let Some(uri) = text_document_uri(params) else {
            return;
        };
        let Some(tracked) = self.protocol.documents.get(uri) else {
            self.error(
                codes::SYNC_NOT_OPEN,
                format!("{uri} is saved without being open"),
            );
            return;
        };
        if let Some(text) = params["text"].as_str()
            && !tracked.lost
            && text != tracked.document.text
        {
            self.error(
                codes::SYNC_SAVE_TEXT_MISMATCH,
                "the saved text differs from the text the changes so far produce".to_string(),
            );
        }
    }

    pub(super) fn publish_diagnostics(&mut self, params: &Value) {
        let Some(uri) = params["uri"].as_str() else {
            return;
        };
        let Some(tracked) = self.protocol.documents.get(uri) else {
            return;
        };
        if tracked.lost {
            return;
        }
        let current = tracked.document.version;
        if let Some(version) = params["version"].as_i64() {
            if version > current {
                self.error(
                    codes::SYNC_DIAGNOSTICS_FOR_FUTURE_VERSION,
                    format!("the diagnostics are for version {version}, but the document is at {current}"),
                );
                return;
            }
            if version < current {
                self.warning(
                    codes::SYNC_DIAGNOSTICS_FOR_OLD_VERSION,
                    format!(
                        "the diagnostics are for version {version}; the document is at {current}"
                    ),
                );
                return;
            }
        }
        let uri = uri.to_string();
        self.check_ranges_in(
            &params["diagnostics"],
            Some(&uri),
            None,
            "/params/diagnostics",
        );
    }

    /// Locates a range in `text`, whose lines are `lines`; reports unusable positions and returns
    /// `None` for them.
    fn locate_range(
        &mut self,
        text: &str,
        lines: &[(usize, usize)],
        encoding: Encoding,
        range: &Value,
        path: &str,
        area: &str,
    ) -> Option<(usize, usize)> {
        let mut bytes = [0usize; 2];
        for (i, end) in ["start", "end"].iter().enumerate() {
            let position = &range[end];
            let (Some(line), Some(character)) =
                (position["line"].as_u64(), position["character"].as_u64())
            else {
                return None;
            };
            let at = format!("{path}/{end}");
            bytes[i] = match document::locate_in(text, lines, encoding, line, character) {
                Located::Exact(b) => b,
                Located::Clamped(b) => {
                    self.warning(
                        if area == "sync" {
                            codes::SYNC_CHARACTER_PAST_LINE_END
                        } else {
                            codes::POSITIONS_CHARACTER_PAST_LINE_END
                        },
                        format!("{at}: character {character} is past the end of line {line}; the specification clamps it to the line length"),
                    );
                    b
                }
                Located::SplitsChar => {
                    self.error(
                        if area == "sync" {
                            codes::SYNC_POSITION_SPLITS_CHARACTER
                        } else {
                            codes::POSITIONS_SPLITS_CHARACTER
                        },
                        format!("{at}: character {character} on line {line} is inside a character in {encoding:?}"),
                    );
                    return None;
                }
                Located::LineOutOfRange => {
                    self.error(
                        if area == "sync" {
                            codes::SYNC_LINE_OUT_OF_RANGE
                        } else {
                            codes::POSITIONS_LINE_OUT_OF_RANGE
                        },
                        format!("{at}: line {line} does not exist"),
                    );
                    return None;
                }
            };
        }
        if bytes[0] > bytes[1] {
            self.error(
                if area == "sync" {
                    codes::SYNC_RANGE_REVERSED
                } else {
                    codes::POSITIONS_RANGE_REVERSED
                },
                format!("{path}: the start is after the end"),
            );
            return None;
        }
        Some((bytes[0], bytes[1]))
    }

    /// Checks every range in `value` against the open document it refers to: the `uri`,
    /// `targetUri` or `textDocument.uri` of an enclosing object, a key of `changes`, or `context`.
    pub(super) fn check_ranges_in(
        &mut self,
        value: &Value,
        context: Option<&str>,
        origin: Option<&str>,
        path: &str,
    ) {
        let mut ranges = Vec::new();
        collect_ranges(value, context, origin, path, &mut ranges);
        let encoding = self.protocol.encoding.unwrap_or(Encoding::Utf16);
        // One result can have thousands of ranges in the same document.
        let mut texts = HashMap::new();
        for (uri, range, at) in ranges {
            let text = texts.entry(uri).or_insert_with_key(|uri| {
                let tracked = self.protocol.documents.get(uri).filter(|d| !d.lost)?;
                let text = tracked.document.text.clone();
                let lines = document::lines(&text);
                Some((text, lines))
            });
            if let Some((text, lines)) = text {
                self.locate_range(text, lines, encoding, &range, &at, "positions");
            }
        }
    }
}

fn units(text: &str, encoding: Encoding) -> u64 {
    (match encoding {
        Encoding::Utf8 => text.len(),
        Encoding::Utf16 => text.encode_utf16().count(),
        Encoding::Utf32 => text.chars().count(),
    }) as u64
}

fn is_range(value: &Value) -> bool {
    ["start", "end"]
        .iter()
        .all(|k| value[k]["line"].is_u64() && value[k]["character"].is_u64())
}

/// Properties whose values are `LSPAny` in every structure that has them: their contents belong to
/// the server, and an object that looks like a range there is not a position in the document.
const ANY_PROPERTIES: &[&str] = &["data", "arguments"];

pub(super) fn collect_ranges(
    value: &Value,
    context: Option<&str>,
    origin: Option<&str>,
    path: &str,
    out: &mut Vec<(String, Value, String)>,
) {
    if is_range(value) {
        if let Some(uri) = context {
            out.push((uri.to_string(), value.clone(), path.to_string()));
        }
        return;
    }
    match value {
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_ranges(item, context, origin, &format!("{path}/{i}"), out);
            }
        }
        Value::Object(object) => {
            let own = object
                .get("uri")
                .or_else(|| object.get("targetUri"))
                .or_else(|| object.get("textDocument").and_then(|d| d.get("uri")))
                .and_then(Value::as_str);
            let context = own.or(context);
            for (key, item) in object {
                let at = format!("{path}/{key}");
                let scope = if key == "originSelectionRange" {
                    origin
                } else {
                    context
                };
                if ANY_PROPERTIES.contains(&key.as_str()) {
                    continue;
                }
                if key == "changes"
                    && let Some(changes) = item.as_object()
                {
                    for (uri, edits) in changes {
                        let pointer = format!("{at}/{}", model::escape(uri));
                        collect_ranges(edits, Some(uri), origin, &pointer, out);
                    }
                } else {
                    collect_ranges(item, scope, origin, &at, out);
                }
            }
        }
        _ => {}
    }
}
