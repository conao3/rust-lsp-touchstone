//! Every finding code. A code is `<area>/<kebab-case>` and has its rule in `docs/rules.md`;
//! `tests/rules.rs` keeps the two in step and keeps the codes out of the other modules.

pub(crate) const FRAMING_MISSING_CONTENT_LENGTH: &str = "framing/missing-content-length";
pub(crate) const FRAMING_CONTENT_LENGTH_UNREADABLE: &str = "framing/content-length-unreadable";
pub(crate) const FRAMING_CONTENT_LENGTH_NOT_A_NUMBER: &str = "framing/content-length-not-a-number";
pub(crate) const FRAMING_DUPLICATE_CONTENT_LENGTH: &str = "framing/duplicate-content-length";
pub(crate) const FRAMING_DUPLICATE_CONTENT_TYPE: &str = "framing/duplicate-content-type";
pub(crate) const FRAMING_HEADER_LINE_TERMINATOR: &str = "framing/header-line-terminator";
pub(crate) const FRAMING_HEADER_FIELD_SEPARATOR: &str = "framing/header-field-separator";
pub(crate) const FRAMING_HEADER_NOT_ASCII: &str = "framing/header-not-ascii";
pub(crate) const FRAMING_UNKNOWN_HEADER_FIELD: &str = "framing/unknown-header-field";
pub(crate) const FRAMING_CONTENT_TYPE_MIME: &str = "framing/content-type-mime";
pub(crate) const FRAMING_CHARSET_UTF8_ALIAS: &str = "framing/charset-utf8-alias";
pub(crate) const FRAMING_CHARSET_UNSUPPORTED: &str = "framing/charset-unsupported";
pub(crate) const FRAMING_CONTENT_NOT_UTF8: &str = "framing/content-not-utf8";
pub(crate) const FRAMING_CONTENT_NOT_JSON: &str = "framing/content-not-json";
pub(crate) const FRAMING_UNEXPECTED_EOF_IN_HEADER: &str = "framing/unexpected-eof-in-header";
pub(crate) const FRAMING_UNEXPECTED_EOF_IN_BODY: &str = "framing/unexpected-eof-in-body";
pub(crate) const FRAMING_HEADER_LINE_TOO_LONG: &str = "framing/header-line-too-long";
pub(crate) const FRAMING_TOO_MANY_HEADER_LINES: &str = "framing/too-many-header-lines";
pub(crate) const FRAMING_CONTENT_TOO_LARGE: &str = "framing/content-too-large";

pub(crate) const JSONRPC_NOT_JSON: &str = "jsonrpc/not-json";
pub(crate) const JSONRPC_NOT_AN_OBJECT: &str = "jsonrpc/not-an-object";
pub(crate) const JSONRPC_VERSION: &str = "jsonrpc/version";
pub(crate) const JSONRPC_METHOD_NOT_A_STRING: &str = "jsonrpc/method-not-a-string";
pub(crate) const JSONRPC_PARAMS_STRUCTURE: &str = "jsonrpc/params-structure";
pub(crate) const JSONRPC_REQUEST_ID_TYPE: &str = "jsonrpc/request-id-type";
pub(crate) const JSONRPC_RESPONSE_ID_TYPE: &str = "jsonrpc/response-id-type";
pub(crate) const JSONRPC_RESULT_AND_ERROR: &str = "jsonrpc/result-and-error";
pub(crate) const JSONRPC_RESPONSE_WITHOUT_RESULT: &str = "jsonrpc/response-without-result";
pub(crate) const JSONRPC_ERROR_NOT_AN_OBJECT: &str = "jsonrpc/error-not-an-object";
pub(crate) const JSONRPC_ERROR_CODE: &str = "jsonrpc/error-code";
pub(crate) const JSONRPC_ERROR_MESSAGE: &str = "jsonrpc/error-message";
pub(crate) const JSONRPC_UNKNOWN_SHAPE: &str = "jsonrpc/unknown-shape";
pub(crate) const JSONRPC_DUPLICATE_REQUEST_ID: &str = "jsonrpc/duplicate-request-id";
pub(crate) const JSONRPC_RESPONSE_TO_UNKNOWN_REQUEST: &str = "jsonrpc/response-to-unknown-request";
pub(crate) const JSONRPC_REQUEST_NEVER_ANSWERED: &str = "jsonrpc/request-never-answered";

pub(crate) const LIFECYCLE_CLIENT_MESSAGE_BEFORE_INITIALIZE_RESULT: &str =
    "lifecycle/client-message-before-initialize-result";
pub(crate) const LIFECYCLE_SERVER_MESSAGE_BEFORE_INITIALIZE_RESULT: &str =
    "lifecycle/server-message-before-initialize-result";
pub(crate) const LIFECYCLE_INITIALIZE_REPEATED: &str = "lifecycle/initialize-repeated";
pub(crate) const LIFECYCLE_INITIALIZED_REPEATED: &str = "lifecycle/initialized-repeated";
pub(crate) const LIFECYCLE_INITIALIZED_WITHOUT_SUCCESS: &str =
    "lifecycle/initialized-without-success";
pub(crate) const LIFECYCLE_CLIENT_MESSAGE_BEFORE_INITIALIZED: &str =
    "lifecycle/client-message-before-initialized";
pub(crate) const LIFECYCLE_CLIENT_MESSAGE_AFTER_SHUTDOWN: &str =
    "lifecycle/client-message-after-shutdown";
pub(crate) const LIFECYCLE_SHUTDOWN_NOT_SENT: &str = "lifecycle/shutdown-not-sent";
pub(crate) const LIFECYCLE_EXIT_NOT_SENT: &str = "lifecycle/exit-not-sent";
pub(crate) const LIFECYCLE_SERVER_EXITED_WITHOUT_EXIT: &str =
    "lifecycle/server-exited-without-exit";

pub(crate) const TYPES_UNKNOWN_METHOD: &str = "types/unknown-method";
pub(crate) const TYPES_WRONG_DIRECTION: &str = "types/wrong-direction";
pub(crate) const TYPES_WRONG_MESSAGE_KIND: &str = "types/wrong-message-kind";
pub(crate) const TYPES_MISSING_PARAMS: &str = "types/missing-params";
pub(crate) const TYPES_UNEXPECTED_PARAMS: &str = "types/unexpected-params";
pub(crate) const TYPES_MISSING_PROPERTY: &str = "types/missing-property";
pub(crate) const TYPES_NULL_FOR_OPTIONAL_PROPERTY: &str = "types/null-for-optional-property";
pub(crate) const TYPES_UNKNOWN_PROPERTY: &str = "types/unknown-property";
pub(crate) const TYPES_WRONG_TYPE: &str = "types/wrong-type";
pub(crate) const TYPES_WRONG_LITERAL: &str = "types/wrong-literal";
pub(crate) const TYPES_UNKNOWN_ENUM_VALUE: &str = "types/unknown-enum-value";
pub(crate) const TYPES_NO_ALTERNATIVE_MATCHES: &str = "types/no-alternative-matches";
pub(crate) const TYPES_UNKNOWN_TYPE: &str = "types/unknown-type";

pub(crate) const CAPABILITY_SERVER_DID_NOT_DECLARE: &str = "capability/server-did-not-declare";
pub(crate) const CAPABILITY_CLIENT_DID_NOT_DECLARE: &str = "capability/client-did-not-declare";
pub(crate) const CAPABILITY_DYNAMIC_REGISTRATION_NOT_SUPPORTED: &str =
    "capability/dynamic-registration-not-supported";
pub(crate) const CAPABILITY_POSITION_ENCODING_NOT_OFFERED: &str =
    "capability/position-encoding-not-offered";
pub(crate) const CAPABILITY_UNKNOWN_POSITION_ENCODING: &str =
    "capability/unknown-position-encoding";

pub(crate) const SYNC_ALREADY_OPEN: &str = "sync/already-open";
pub(crate) const SYNC_NOT_OPEN: &str = "sync/not-open";
pub(crate) const SYNC_VERSION_NOT_INCREASING: &str = "sync/version-not-increasing";
pub(crate) const SYNC_INCREMENTAL_NOT_NEGOTIATED: &str = "sync/incremental-not-negotiated";
pub(crate) const SYNC_POSITION_SPLITS_CHARACTER: &str = "sync/position-splits-character";
pub(crate) const SYNC_LINE_OUT_OF_RANGE: &str = "sync/line-out-of-range";
pub(crate) const SYNC_CHARACTER_PAST_LINE_END: &str = "sync/character-past-line-end";
pub(crate) const SYNC_RANGE_REVERSED: &str = "sync/range-reversed";
pub(crate) const SYNC_RANGE_LENGTH_MISMATCH: &str = "sync/range-length-mismatch";
pub(crate) const SYNC_SAVE_TEXT_MISMATCH: &str = "sync/save-text-mismatch";
pub(crate) const SYNC_DIAGNOSTICS_FOR_FUTURE_VERSION: &str = "sync/diagnostics-for-future-version";
pub(crate) const SYNC_DIAGNOSTICS_FOR_OLD_VERSION: &str = "sync/diagnostics-for-old-version";

pub(crate) const POSITIONS_SPLITS_CHARACTER: &str = "positions/splits-character";
pub(crate) const POSITIONS_LINE_OUT_OF_RANGE: &str = "positions/line-out-of-range";
pub(crate) const POSITIONS_CHARACTER_PAST_LINE_END: &str = "positions/character-past-line-end";
pub(crate) const POSITIONS_RANGE_REVERSED: &str = "positions/range-reversed";

pub(crate) const CANCEL_UNKNOWN_REQUEST: &str = "cancel/unknown-request";
pub(crate) const CANCEL_CANCELLED_WITHOUT_REQUEST: &str = "cancel/cancelled-without-request";

pub(crate) const PROGRESS_UNKNOWN_TOKEN: &str = "progress/unknown-token";
pub(crate) const PROGRESS_TOKEN_ALREADY_EXISTS: &str = "progress/token-already-exists";
pub(crate) const PROGRESS_BEFORE_CREATE_RESPONSE: &str = "progress/before-create-response";
pub(crate) const PROGRESS_UNKNOWN_KIND: &str = "progress/unknown-kind";
pub(crate) const PROGRESS_OUT_OF_ORDER: &str = "progress/out-of-order";

pub(crate) const CLIENT_APPLY_EDIT_NOT_REFLECTED: &str = "client/apply-edit-not-reflected";
pub(crate) const CLIENT_APPLY_EDIT_REFUSED: &str = "client/apply-edit-refused";
pub(crate) const CLIENT_CONFIGURATION_LENGTH_MISMATCH: &str =
    "client/configuration-length-mismatch";
pub(crate) const SEMANTIC_TOKENS_INVALID: &str = "semantic-tokens/invalid-data";
