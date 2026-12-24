//! The record: one JSON line per message, and a `SessionEnd` line when the session ends.

use std::io::Write;

use serde::Serialize;

use super::{EndedBy, Monitor};

/// The line a record gets when its session ends.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SessionEnd {
    pub(super) session_id: u64,
    pub(super) ended_by: EndedBy,
    pub(super) exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct SessionEndLine {
    #[serde(rename = "SessionEnd")]
    pub(super) end: SessionEnd,
}

impl Monitor {
    /// Returns an I/O error if writing to the NDJSON record file failed during the session.
    pub fn check_record_ok(&self) -> std::io::Result<()> {
        if let Some(err) = self.record_error.lock().unwrap().as_ref() {
            return Err(std::io::Error::other(format!(
                "failed to write record: {err}"
            )));
        }
        Ok(())
    }

    pub(super) fn write_record<T: Serialize>(&self, item: &T) {
        let Some(record) = &self.record else {
            return;
        };
        let result = serde_json::to_vec(item)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
            .and_then(|mut bytes| {
                bytes.push(b'\n');
                record.lock().unwrap().write_all(&bytes)
            });
        if let Err(err) = result {
            let mut slot = self.record_error.lock().unwrap();
            if slot.is_none() {
                eprintln!("lsp-touchstone: failed to write record: {err}");
                *slot = Some(err.to_string());
            }
        }
    }
}
