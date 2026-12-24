//! Types against the meta model, capabilities in both directions and dynamic registrations.

use serde_json::Value;

use crate::codes;
use crate::document;
use crate::finding::Severity;
use crate::jsonrpc::Kind;
use crate::model::{self, MessageDef, MessageDirection};
use crate::position::Encoding;

use super::Check;

impl Check<'_> {
    pub(super) fn types(
        &mut self,
        kind: Kind,
        method: &str,
        def: Option<&MessageDef>,
        value: &Value,
    ) {
        let Some(def) = def else {
            if !method.starts_with("$/") {
                self.warning(
                    codes::TYPES_UNKNOWN_METHOD,
                    format!("the specification defines no method {method}"),
                );
            }
            return;
        };
        let expected_direction = if self.from_client {
            MessageDirection::ClientToServer
        } else {
            MessageDirection::ServerToClient
        };
        if def.direction != MessageDirection::Both && def.direction != expected_direction {
            self.error(
                codes::TYPES_WRONG_DIRECTION,
                format!(
                    "{method} is sent from the {}",
                    if def.direction == MessageDirection::ClientToServer {
                        "client to the server"
                    } else {
                        "server to the client"
                    }
                ),
            );
        }
        if def.is_request != (kind == Kind::Request) {
            self.error(
                codes::TYPES_WRONG_MESSAGE_KIND,
                format!(
                    "{method} is a {}",
                    if def.is_request {
                        "request"
                    } else {
                        "notification"
                    }
                ),
            );
        }
        match (&def.params, value.get("params")) {
            (Some(ty), Some(params)) => {
                let issues = model::model().validate(ty, params, "/params");
                self.issues(issues);
            }
            (Some(_), None) => self.error(
                codes::TYPES_MISSING_PARAMS,
                format!("{method} requires params"),
            ),
            (None, Some(_)) => self.warning(
                codes::TYPES_UNEXPECTED_PARAMS,
                format!("{method} takes no params"),
            ),
            (None, None) => {}
        }
    }

    fn server_declares(&self, path: &str) -> bool {
        let caps = &self.protocol.server_capabilities;
        if let Some(rest) = path.strip_prefix("textDocumentSync") {
            if let Some(kind) = caps["textDocumentSync"].as_i64() {
                return match rest {
                    "" | ".openClose" | ".change" => kind > 0,
                    _ => false,
                };
            }
            if matches!(rest, "" | ".change") && caps["textDocumentSync"].is_object() {
                return caps["textDocumentSync"]["change"]
                    .as_i64()
                    .is_some_and(|k| k > 0);
            }
        }
        model::capability(caps, path).is_some()
    }

    pub(super) fn capability(&mut self, kind: Kind, def: &MessageDef, params: &Value) {
        if !self.protocol.initialize_answered
            || (def.direction == MessageDirection::ClientToServer) != self.from_client
                && def.direction != MessageDirection::Both
        {
            return;
        }
        let severity = if kind == Kind::Request {
            Severity::Error
        } else {
            Severity::Warning
        };
        if self.from_client {
            let Some(path) = &def.server_capability else {
                return;
            };
            let registration = def.registration_method.as_deref().unwrap_or(&def.method);
            let registered = self
                .protocol
                .registrations
                .values()
                .any(|m| m == registration);
            if !self.server_declares(path) && !registered {
                self.push(
                    severity,
                    codes::CAPABILITY_SERVER_DID_NOT_DECLARE,
                    format!(
                        "the server declared neither {path} nor a dynamic registration of {registration}"
                    ),
                );
            }
        } else {
            if let Some(path) = &def.client_capability
                && model::capability(&self.protocol.client_capabilities, path).is_none()
            {
                self.push(
                    severity,
                    codes::CAPABILITY_CLIENT_DID_NOT_DECLARE,
                    format!("the client did not declare {path}"),
                );
            }
            if def.method == "client/registerCapability" {
                self.dynamic_registrations(params);
            }
        }
    }

    fn dynamic_registrations(&mut self, params: &Value) {
        for registration in params["registrations"].as_array().into_iter().flatten() {
            let Some(method) = registration["method"].as_str() else {
                continue;
            };
            let Some(path) = model::model()
                .registered_by(method)
                .filter_map(|def| def.client_capability.clone())
                .min_by_key(|p| (p.len(), p.clone()))
            else {
                continue;
            };
            let caps = &self.protocol.client_capabilities;
            let supported = std::iter::successors(Some(path.as_str()), |p| {
                p.rsplit_once('.').map(|(parent, _)| parent)
            })
            .any(|p| {
                model::capability(caps, &format!("{p}.dynamicRegistration"))
                    .is_some_and(|v| v == &Value::Bool(true))
            });
            if !supported {
                self.error(
                    codes::CAPABILITY_DYNAMIC_REGISTRATION_NOT_SUPPORTED,
                    format!("the client did not declare {path}.dynamicRegistration for {method}"),
                );
            }
        }
    }

    pub(super) fn initialize_result(&mut self, result: &Value) {
        let caps = result["capabilities"].clone();
        let offered: Vec<String> =
            self.protocol.client_capabilities["general"]["positionEncodings"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_else(|| vec!["utf-16".to_string()]);
        let chosen = caps["positionEncoding"]
            .as_str()
            .unwrap_or("utf-16")
            .to_string();
        if chosen != "utf-16" && !offered.contains(&chosen) {
            self.error(
                codes::CAPABILITY_POSITION_ENCODING_NOT_OFFERED,
                format!("the server chose {chosen}, which the client did not offer ({offered:?})"),
            );
        }
        let encoding = match document::encoding_of(&chosen) {
            Some(encoding) => encoding,
            None => {
                self.warning(
                    codes::CAPABILITY_UNKNOWN_POSITION_ENCODING,
                    format!("lsp-touchstone does not know the position encoding {chosen}; positions are read as utf-16"),
                );
                Encoding::Utf16
            }
        };
        self.protocol.encoding = Some(encoding);
        self.protocol.sync_kind = caps["textDocumentSync"]
            .as_i64()
            .or_else(|| caps["textDocumentSync"]["change"].as_i64())
            .unwrap_or(0);
        self.protocol.server_capabilities = caps;
    }
}
