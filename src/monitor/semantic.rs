//! Semantic token edits address individual integers in the original flattened array.
use serde::Deserialize;
use serde_json::Value;

use crate::codes;
use crate::document::{self, Located};
use crate::position::Encoding;

use super::Check;

pub(crate) const FULL: &str = "textDocument/semanticTokens/full";
pub(crate) const DELTA: &str = "textDocument/semanticTokens/full/delta";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edit {
    start: usize,
    delete_count: usize,
    #[serde(default)]
    data: Vec<u32>,
}

fn reconstruct(base: &[u32], mut edits: Vec<Edit>) -> Result<Vec<u32>, String> {
    edits.sort_by_key(|e| e.start);
    let mut data = Vec::new();
    let mut cursor = 0;
    for edit in edits {
        let Some(prefix) = base.get(cursor..edit.start) else {
            return Err(format!(
                "overlapping or out-of-bounds edit at integer {}",
                edit.start
            ));
        };
        if edit.delete_count > base.len() - edit.start {
            return Err(format!(
                "deleting {} integers at {} exceeds length {}",
                edit.delete_count,
                edit.start,
                base.len()
            ));
        }
        data.extend_from_slice(prefix);
        data.extend(edit.data);
        cursor = edit.start + edit.delete_count;
    }
    data.extend_from_slice(&base[cursor..]);
    Ok(data)
}

#[derive(Debug, Clone, Default)]
pub(super) struct Tokens {
    id: Option<String>,
    data: Vec<u32>,
    // Compare only with a full request sent after the delta response.
    compare_after: Option<u64>,
}

impl Tokens {
    pub(super) fn changed(&mut self) {
        self.compare_after = None;
    }

    pub(super) fn observe(
        &mut self,
        method: &str,
        params: &Value,
        result: &Value,
        request: u64,
        response: u64,
    ) -> Result<(), String> {
        if !matches!(method, FULL | DELTA) {
            return Ok(());
        }
        let previous = std::mem::take(self);
        // Partial results can carry additional data outside the final response.
        if result.is_null() || params.get("partialResultToken").is_some() {
            return Ok(());
        }
        let data = if let Some(data) = result.get("data") {
            Vec::<u32>::deserialize(data).map_err(|e| e.to_string())?
        } else if method == DELTA
            && previous.id.is_some()
            && previous.id.as_deref() == params["previousResultId"].as_str()
        {
            let edits = Vec::<Edit>::deserialize(&result["edits"]).map_err(|e| e.to_string())?;
            reconstruct(&previous.data, edits)?
        } else {
            // Older or unobserved result id. Type validation still checks the response.
            return Ok(());
        };
        if !data.len().is_multiple_of(5) {
            return Err(format!(
                "semantic tokens have {} integers, expected groups of five",
                data.len()
            ));
        }
        self.id = result["resultId"].as_str().map(str::to_owned);
        self.data = data;
        if method == DELTA {
            self.compare_after = Some(response);
        } else if previous.compare_after.is_some_and(|seq| seq < request)
            && previous.data != self.data
        {
            let index = previous
                .data
                .iter()
                .zip(&self.data)
                .position(|(a, b)| a != b)
                .unwrap_or(previous.data.len().min(self.data.len()));
            return Err(format!(
                "semantic token delta differs from fresh full at integer {index} (lengths {} and {})",
                previous.data.len(),
                self.data.len()
            ));
        }
        Ok(())
    }
}

impl Check<'_> {
    /// Checks the start and end of every known token against the open document. One wrong length
    /// moves all later tokens, so this stops at the first error and reports one clamped position.
    pub(super) fn check_token_positions(&mut self, uri: &str) {
        let encoding = self.protocol.encoding.unwrap_or(Encoding::Utf16);
        let multiline = self.protocol.client_capabilities["textDocument"]["semanticTokens"]["multilineTokenSupport"]
            == true;
        let Some(tracked) = self.protocol.documents.get(uri).filter(|d| !d.lost) else {
            return;
        };
        let text = &tracked.document.text;
        let lines = document::lines(text);
        let mut line = 0u64;
        let mut character = 0u64;
        // The byte offset of the previous token's start, or of the start of a new line.
        let mut from = 0;
        let mut clamped = None;
        let mut error = None;
        'tokens: for (i, token) in tracked.tokens.data.as_chunks::<5>().0.iter().enumerate() {
            let [delta_line, delta_start, length, ..] = token.map(u64::from);
            if delta_line > 0 {
                line += delta_line;
                character = 0;
            }
            let Some(&(start, end)) = usize::try_from(line).ok().and_then(|l| lines.get(l)) else {
                error = Some((
                    codes::POSITIONS_LINE_OUT_OF_RANGE,
                    format!("{uri}: semantic token {i}: line {line} does not exist"),
                ));
                break;
            };
            if delta_line > 0 {
                from = start;
            }
            character += delta_start;
            for (side, units, at) in [
                ("start", delta_start, character),
                ("end", length, character + length),
            ] {
                match document::locate_in_span(text, (from, end), encoding, units) {
                    Located::Exact(byte) if side == "start" => from = byte,
                    Located::Clamped(byte) => {
                        if side == "start" || !multiline {
                            clamped.get_or_insert_with(|| {
                                format!("{uri}: semantic token {i}: its {side}, character {at}, is past the end of line {line} in {encoding:?}")
                            });
                        }
                        if side == "start" {
                            from = byte;
                            break;
                        }
                    }
                    Located::SplitsChar => {
                        error = Some((
                            codes::POSITIONS_SPLITS_CHARACTER,
                            format!(
                                "{uri}: semantic token {i}: its {side}, character {at} on line {line}, is inside a character in {encoding:?}"
                            ),
                        ));
                        break 'tokens;
                    }
                    Located::Exact(_) | Located::LineOutOfRange => {}
                }
            }
        }
        if let Some(message) = clamped {
            self.warning(codes::POSITIONS_CHARACTER_PAST_LINE_END, message);
        }
        if let Some((code, message)) = error {
            self.error(code, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn apply(edits: Value) -> Result<Vec<u32>, String> {
        reconstruct(&[0, 1, 2, 3, 4], Vec::deserialize(&edits).unwrap())
    }

    #[test]
    fn edits_use_original_integer_offsets() {
        assert_eq!(apply(json!([])).unwrap(), [0, 1, 2, 3, 4]);
        assert_eq!(
            apply(json!([
                {"start":5,"deleteCount":0,"data":[7]},
                {"start":3,"deleteCount":2},
                {"start":1,"deleteCount":1,"data":[8,9]}
            ]))
            .unwrap(),
            [0, 8, 9, 2, 7]
        );
    }

    #[test]
    fn rejects_invalid_ranges() {
        for edits in [
            json!([{"start":6,"deleteCount":0}]),
            json!([{"start":4,"deleteCount":2}]),
            json!([{"start":0,"deleteCount":3},{"start":2,"deleteCount":1}]),
        ] {
            assert!(apply(edits).is_err());
        }
    }

    #[test]
    fn matches_ids_and_resets_comparison_on_change() {
        let mut tokens = Tokens::default();
        let full = json!({"resultId":"a","data":[0,1,2,3,4]});
        let delta = json!({"edits":[{"start":2,"deleteCount":1,"data":[9]}]});
        let params = json!({"previousResultId":"a"});
        tokens.observe(FULL, &Value::Null, &full, 1, 2).unwrap();
        tokens.observe(DELTA, &params, &delta, 3, 4).unwrap();
        tokens.changed();
        tokens.observe(FULL, &Value::Null, &full, 5, 6).unwrap();
        tokens
            .observe(DELTA, &json!({"previousResultId":"b"}), &delta, 7, 8)
            .unwrap();
        tokens.observe(FULL, &Value::Null, &full, 9, 10).unwrap();
        tokens
            .observe(
                DELTA,
                &params,
                &json!({"edits":[{"start":0,"deleteCount":1}]}),
                11,
                12,
            )
            .unwrap_err();
    }
}
