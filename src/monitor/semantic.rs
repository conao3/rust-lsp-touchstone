//! Semantic token edits address individual integers in the original flattened array.
use serde::Deserialize;
use serde_json::Value;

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
