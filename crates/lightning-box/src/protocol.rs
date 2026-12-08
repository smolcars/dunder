use std::fmt;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Largest integer every JSON reader (IEEE-754 double) keeps exact (`2^53 - 1`).
pub const MAX_SAFE_INT: u64 = (1u64 << 53) - 1;

/// Maximum byte length of `payResponse.metadata` (4 KiB).
pub const MAX_METADATA_BYTES: usize = 4 * 1024;

/// Maximum value of `payResponse.commentAllowed`.
pub const MAX_COMMENT_ALLOWED: u64 = 1_000;

/// Maximum byte length of `invoiceResponse.paymentRequest` (4 KiB).
pub const MAX_PAYMENT_REQUEST_BYTES: usize = 4 * 1024;

/// Maximum character count of `invoiceResponse.successMessage` (LUD-09).
pub const MAX_SUCCESS_MESSAGE_CHARS: usize = 144;

/// Maximum character count of `error.reason`.
pub const MAX_ERROR_REASON_CHARS: usize = 144;

/// Messages sent from Dunder to a connected wallet over the WebSocket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub enum ServerMessage {
    #[serde(rename = "challenge")]
    Challenge { challenge: String },
    #[serde(rename = "ready")]
    Ready {
        alias: String,
        address: String,
        #[serde(rename = "balanceMsat")]
        balance_msat: u64,
    },
    #[serde(rename = "payRequest")]
    PayRequest { id: u64, address: String },
    #[serde(rename = "invoiceRequest")]
    InvoiceRequest {
        id: u64,
        address: String,
        #[serde(rename = "amountMsat")]
        amount_msat: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        comment: Option<String>,
        #[serde(rename = "payerData", skip_serializing_if = "Option::is_none")]
        payer_data: Option<serde_json::Value>,
    },
    #[serde(rename = "balance")]
    Balance {
        #[serde(rename = "balanceMsat")]
        balance_msat: u64,
    },
}

/// Validated LUD-18 field requirement (`{"mandatory": true|false}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PayerDataField {
    mandatory: bool,
}

impl PayerDataField {
    pub const fn mandatory(self) -> bool {
        self.mandatory
    }
}

/// Validated LUD-18 `payerData` specification (only `name` and `identifier` are allowed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PayerDataSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<PayerDataField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identifier: Option<PayerDataField>,
}

impl PayerDataSpec {
    pub const fn name(&self) -> Option<PayerDataField> {
        self.name
    }

    pub const fn identifier(&self) -> Option<PayerDataField> {
        self.identifier
    }

    pub const fn is_empty(&self) -> bool {
        self.name.is_none() && self.identifier.is_none()
    }
}

/// A validated `payResponse` from a wallet. Can only be constructed through validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPayResponse {
    id: u64,
    min_sendable_msat: u64,
    max_sendable_msat: u64,
    metadata: String,
    comment_allowed: u64,
    payer_data: Option<PayerDataSpec>,
}

impl ValidatedPayResponse {
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub const fn min_sendable_msat(&self) -> u64 {
        self.min_sendable_msat
    }

    pub const fn max_sendable_msat(&self) -> u64 {
        self.max_sendable_msat
    }

    pub fn metadata(&self) -> &str {
        &self.metadata
    }

    pub const fn comment_allowed(&self) -> u64 {
        self.comment_allowed
    }

    pub const fn payer_data(&self) -> Option<PayerDataSpec> {
        self.payer_data
    }
}

/// A validated `invoiceResponse` from a wallet. Can only be constructed through validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedInvoiceResponse {
    id: u64,
    payment_request: String,
    success_message: Option<String>,
}

impl ValidatedInvoiceResponse {
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub fn payment_request(&self) -> &str {
        &self.payment_request
    }

    pub fn success_message(&self) -> Option<&str> {
        self.success_message.as_deref()
    }
}

/// A validated `error` message from a wallet. Can only be constructed through validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedErrorResponse {
    id: u64,
    reason: String,
}

impl ValidatedErrorResponse {
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// Validated post-authentication message received from a wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletMessage {
    PayResponse(ValidatedPayResponse),
    InvoiceResponse(ValidatedInvoiceResponse),
    Error(ValidatedErrorResponse),
}

impl WalletMessage {
    pub const fn id(&self) -> u64 {
        match self {
            Self::PayResponse(r) => r.id(),
            Self::InvoiceResponse(r) => r.id(),
            Self::Error(r) => r.id(),
        }
    }
}

/// Errors returned by [`parse_wallet_message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    MalformedJson,
    UnknownType,
    MissingField(&'static str),
    UnexpectedField,
    IntegerOutOfRange(&'static str),
    InvalidSendableRange,
    InvalidMetadata,
    InvalidCommentAllowed,
    InvalidPaymentRequest,
    InvalidSuccessMessage,
    InvalidErrorReason,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedJson => write!(f, "wallet message is not a valid JSON object"),
            Self::UnknownType => write!(f, "unknown wallet message type"),
            Self::MissingField(field) => write!(f, "missing required field {field}"),
            Self::UnexpectedField => write!(f, "unexpected field for wallet message type"),
            Self::IntegerOutOfRange(field) => {
                write!(f, "integer field {field} exceeds 2^53 - 1")
            }
            Self::InvalidSendableRange => {
                write!(
                    f,
                    "minSendableMsat and maxSendableMsat must satisfy 1 <= min <= max <= 2^53 - 1"
                )
            }
            Self::InvalidMetadata => {
                write!(
                    f,
                    "metadata must be at most 4 KiB JSON array of [string, string] pairs with exactly one text/plain entry"
                )
            }
            Self::InvalidCommentAllowed => {
                write!(f, "commentAllowed must be at most {MAX_COMMENT_ALLOWED}")
            }
            Self::InvalidPaymentRequest => {
                write!(
                    f,
                    "paymentRequest must be at most 4 KiB of lower-case letters and digits starting with ln"
                )
            }
            Self::InvalidSuccessMessage => {
                write!(
                    f,
                    "successMessage must be 1 to {MAX_SUCCESS_MESSAGE_CHARS} non-control characters"
                )
            }
            Self::InvalidErrorReason => {
                write!(
                    f,
                    "error reason must be 1 to {MAX_ERROR_REASON_CHARS} non-control characters"
                )
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Parses and validates a post-authentication wallet message strictly.
///
/// Rejects non-objects, unknown message types, unknown fields, duplicate keys (at every
/// object level), wrong JSON types (including floats and negatives), integers above
/// `2^53 - 1`, and any violation of the forwarding rules.
pub fn parse_wallet_message(input: &str) -> Result<WalletMessage, ProtocolError> {
    let first = input
        .bytes()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    if first != Some(b'{') {
        return Err(ProtocolError::MalformedJson);
    }

    let raw: RawWalletMessage =
        serde_json::from_str(input).map_err(|_| ProtocolError::MalformedJson)?;

    let msg_type = raw.msg_type.ok_or(ProtocolError::MissingField("type"))?;
    let id = raw.id.ok_or(ProtocolError::MissingField("id"))?;
    if id > MAX_SAFE_INT {
        return Err(ProtocolError::IntegerOutOfRange("id"));
    }

    match msg_type.as_str() {
        "payResponse" => {
            if raw.seen_payment_request || raw.seen_success_message || raw.seen_reason {
                return Err(ProtocolError::UnexpectedField);
            }
            let min_sendable_msat = raw
                .min_sendable_msat
                .ok_or(ProtocolError::MissingField("minSendableMsat"))?;
            let max_sendable_msat = raw
                .max_sendable_msat
                .ok_or(ProtocolError::MissingField("maxSendableMsat"))?;
            let metadata = raw
                .metadata
                .ok_or(ProtocolError::MissingField("metadata"))?;
            let comment_allowed = raw.comment_allowed.unwrap_or(0);
            let validated = validate_pay_response(
                id,
                min_sendable_msat,
                max_sendable_msat,
                metadata,
                comment_allowed,
                raw.payer_data,
            )?;
            Ok(WalletMessage::PayResponse(validated))
        }
        "invoiceResponse" => {
            if raw.seen_min_sendable
                || raw.seen_max_sendable
                || raw.seen_metadata
                || raw.seen_comment_allowed
                || raw.seen_payer_data
                || raw.seen_reason
            {
                return Err(ProtocolError::UnexpectedField);
            }
            let payment_request = raw
                .payment_request
                .ok_or(ProtocolError::MissingField("paymentRequest"))?;
            let validated = validate_invoice_response(id, payment_request, raw.success_message)?;
            Ok(WalletMessage::InvoiceResponse(validated))
        }
        "error" => {
            if raw.seen_min_sendable
                || raw.seen_max_sendable
                || raw.seen_metadata
                || raw.seen_comment_allowed
                || raw.seen_payer_data
                || raw.seen_payment_request
                || raw.seen_success_message
            {
                return Err(ProtocolError::UnexpectedField);
            }
            let reason = raw.reason.ok_or(ProtocolError::MissingField("reason"))?;
            let validated = validate_error_response(id, reason)?;
            Ok(WalletMessage::Error(validated))
        }
        _ => Err(ProtocolError::UnknownType),
    }
}

fn validate_pay_response(
    id: u64,
    min_sendable_msat: u64,
    max_sendable_msat: u64,
    metadata: String,
    comment_allowed: u64,
    payer_data: Option<PayerDataSpec>,
) -> Result<ValidatedPayResponse, ProtocolError> {
    if min_sendable_msat == 0
        || min_sendable_msat > max_sendable_msat
        || max_sendable_msat > MAX_SAFE_INT
    {
        return Err(ProtocolError::InvalidSendableRange);
    }
    if comment_allowed > MAX_COMMENT_ALLOWED {
        return Err(ProtocolError::InvalidCommentAllowed);
    }
    validate_metadata(&metadata)?;
    let payer_data = payer_data.filter(|spec| !spec.is_empty());
    Ok(ValidatedPayResponse {
        id,
        min_sendable_msat,
        max_sendable_msat,
        metadata,
        comment_allowed,
        payer_data,
    })
}

fn validate_metadata(metadata: &str) -> Result<(), ProtocolError> {
    if metadata.len() > MAX_METADATA_BYTES {
        return Err(ProtocolError::InvalidMetadata);
    }
    let entries: Vec<[String; 2]> =
        serde_json::from_str(metadata).map_err(|_| ProtocolError::InvalidMetadata)?;
    let plain_count = entries
        .iter()
        .filter(|[kind, _]| kind == "text/plain")
        .count();
    if plain_count != 1 {
        return Err(ProtocolError::InvalidMetadata);
    }
    Ok(())
}

fn validate_invoice_response(
    id: u64,
    payment_request: String,
    success_message: Option<String>,
) -> Result<ValidatedInvoiceResponse, ProtocolError> {
    if payment_request.len() <= 2
        || payment_request.len() > MAX_PAYMENT_REQUEST_BYTES
        || !payment_request.starts_with("ln")
        || !payment_request
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(ProtocolError::InvalidPaymentRequest);
    }
    if let Some(ref msg) = success_message
        && !is_valid_short_text(msg, MAX_SUCCESS_MESSAGE_CHARS)
    {
        return Err(ProtocolError::InvalidSuccessMessage);
    }
    Ok(ValidatedInvoiceResponse {
        id,
        payment_request,
        success_message,
    })
}

fn validate_error_response(
    id: u64,
    reason: String,
) -> Result<ValidatedErrorResponse, ProtocolError> {
    if !is_valid_short_text(&reason, MAX_ERROR_REASON_CHARS) {
        return Err(ProtocolError::InvalidErrorReason);
    }
    Ok(ValidatedErrorResponse { id, reason })
}

fn is_valid_short_text(text: &str, max_chars: usize) -> bool {
    !text.is_empty() && !text.chars().any(char::is_control) && text.chars().count() <= max_chars
}

/// Custom deserializer that reads a JSON object directly via `deserialize_map`, rejecting
/// non-objects, unknown fields, and duplicate keys (including duplicate optional/null keys)
/// without buffering into `serde_json::Value` or serde's internal `Content`.
struct RawWalletMessage {
    msg_type: Option<String>,
    id: Option<u64>,
    min_sendable_msat: Option<u64>,
    max_sendable_msat: Option<u64>,
    metadata: Option<String>,
    comment_allowed: Option<u64>,
    payer_data: Option<PayerDataSpec>,
    payment_request: Option<String>,
    success_message: Option<String>,
    reason: Option<String>,
    seen_min_sendable: bool,
    seen_max_sendable: bool,
    seen_metadata: bool,
    seen_comment_allowed: bool,
    seen_payer_data: bool,
    seen_payment_request: bool,
    seen_success_message: bool,
    seen_reason: bool,
}

impl<'de> Deserialize<'de> for RawWalletMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MsgVisitor;

        impl<'de> Visitor<'de> for MsgVisitor {
            type Value = RawWalletMessage;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a wallet message JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = RawWalletMessage {
                    msg_type: None,
                    id: None,
                    min_sendable_msat: None,
                    max_sendable_msat: None,
                    metadata: None,
                    comment_allowed: None,
                    payer_data: None,
                    payment_request: None,
                    success_message: None,
                    reason: None,
                    seen_min_sendable: false,
                    seen_max_sendable: false,
                    seen_metadata: false,
                    seen_comment_allowed: false,
                    seen_payer_data: false,
                    seen_payment_request: false,
                    seen_success_message: false,
                    seen_reason: false,
                };
                let mut seen_type = false;
                let mut seen_id = false;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            if seen_type {
                                return Err(de::Error::duplicate_field("type"));
                            }
                            seen_type = true;
                            out.msg_type = Some(map.next_value()?);
                        }
                        "id" => {
                            if seen_id {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            seen_id = true;
                            out.id = Some(map.next_value()?);
                        }
                        "minSendableMsat" => {
                            if out.seen_min_sendable {
                                return Err(de::Error::duplicate_field("minSendableMsat"));
                            }
                            out.seen_min_sendable = true;
                            out.min_sendable_msat = Some(map.next_value()?);
                        }
                        "maxSendableMsat" => {
                            if out.seen_max_sendable {
                                return Err(de::Error::duplicate_field("maxSendableMsat"));
                            }
                            out.seen_max_sendable = true;
                            out.max_sendable_msat = Some(map.next_value()?);
                        }
                        "metadata" => {
                            if out.seen_metadata {
                                return Err(de::Error::duplicate_field("metadata"));
                            }
                            out.seen_metadata = true;
                            out.metadata = Some(map.next_value()?);
                        }
                        "commentAllowed" => {
                            if out.seen_comment_allowed {
                                return Err(de::Error::duplicate_field("commentAllowed"));
                            }
                            out.seen_comment_allowed = true;
                            out.comment_allowed = map.next_value()?;
                        }
                        "payerData" => {
                            if out.seen_payer_data {
                                return Err(de::Error::duplicate_field("payerData"));
                            }
                            out.seen_payer_data = true;
                            out.payer_data = map.next_value()?;
                        }
                        "paymentRequest" => {
                            if out.seen_payment_request {
                                return Err(de::Error::duplicate_field("paymentRequest"));
                            }
                            out.seen_payment_request = true;
                            out.payment_request = Some(map.next_value()?);
                        }
                        "successMessage" => {
                            if out.seen_success_message {
                                return Err(de::Error::duplicate_field("successMessage"));
                            }
                            out.seen_success_message = true;
                            out.success_message = map.next_value()?;
                        }
                        "reason" => {
                            if out.seen_reason {
                                return Err(de::Error::duplicate_field("reason"));
                            }
                            out.seen_reason = true;
                            out.reason = Some(map.next_value()?);
                        }
                        _ => {
                            return Err(de::Error::unknown_field(
                                &key,
                                &[
                                    "type",
                                    "id",
                                    "minSendableMsat",
                                    "maxSendableMsat",
                                    "metadata",
                                    "commentAllowed",
                                    "payerData",
                                    "paymentRequest",
                                    "successMessage",
                                    "reason",
                                ],
                            ));
                        }
                    }
                }

                Ok(out)
            }
        }

        deserializer.deserialize_map(MsgVisitor)
    }
}

impl<'de> Deserialize<'de> for PayerDataSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SpecVisitor;

        impl<'de> Visitor<'de> for SpecVisitor {
            type Value = PayerDataSpec;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a payerData JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut name = None;
                let mut identifier = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value()?);
                        }
                        "identifier" => {
                            if identifier.is_some() {
                                return Err(de::Error::duplicate_field("identifier"));
                            }
                            identifier = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, &["name", "identifier"])),
                    }
                }
                Ok(PayerDataSpec { name, identifier })
            }
        }

        deserializer.deserialize_map(SpecVisitor)
    }
}

impl<'de> Deserialize<'de> for PayerDataField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;

        impl<'de> Visitor<'de> for FieldVisitor {
            type Value = PayerDataField;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a payerData field object with mandatory boolean")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut mandatory = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "mandatory" => {
                            if mandatory.is_some() {
                                return Err(de::Error::duplicate_field("mandatory"));
                            }
                            mandatory = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, &["mandatory"])),
                    }
                }
                let mandatory = mandatory.ok_or_else(|| de::Error::missing_field("mandatory"))?;
                Ok(PayerDataField { mandatory })
            }
        }

        deserializer.deserialize_map(FieldVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pay_response_table() {
        let valid_meta = r#"[["text/plain","Pay alice"],["text/identifier","alice@example.com"]]"#;
        let valid_meta_json = match serde_json::to_string(valid_meta) {
            Ok(s) => s,
            Err(err) => panic!("serialize valid_meta: {err}"),
        };
        let max_safe = MAX_SAFE_INT;
        let over_safe = MAX_SAFE_INT + 1;
        let big_meta = format!(r#"[["text/plain","{}"]]"#, "x".repeat(MAX_METADATA_BYTES));
        let big_meta_json = match serde_json::to_string(&big_meta) {
            Ok(s) => s,
            Err(err) => panic!("serialize big_meta: {err}"),
        };

        let accepted = [
            format!(
                r#"{{"type":"payResponse","id":1,"minSendableMsat":1000,"maxSendableMsat":100000,"metadata":{valid_meta_json}}}"#
            ),
            format!(
                r#"{{"metadata":{valid_meta_json},"maxSendableMsat":{max_safe},"minSendableMsat":1,"id":{max_safe},"type":"payResponse","commentAllowed":1000,"payerData":{{"name":{{"mandatory":true}},"identifier":{{"mandatory":false}}}}}}"#
            ),
            format!(
                r#"{{"type":"payResponse","id":2,"minSendableMsat":10,"maxSendableMsat":10,"metadata":{valid_meta_json},"commentAllowed":0,"payerData":{{}}}}"#
            ),
            format!(
                r#"{{"type":"payResponse","id":3,"minSendableMsat":10,"maxSendableMsat":20,"metadata":{valid_meta_json},"commentAllowed":null,"payerData":null}}"#
            ),
        ];

        for raw in &accepted {
            assert!(
                matches!(parse_wallet_message(raw), Ok(WalletMessage::PayResponse(_))),
                "expected accepted payResponse: {raw}"
            );
        }

        // Empty payerData object normalizes to None.
        match parse_wallet_message(&accepted[2]) {
            Ok(WalletMessage::PayResponse(resp)) => {
                assert_eq!(resp.comment_allowed(), 0);
                assert_eq!(resp.payer_data(), None);
            }
            other => panic!("expected PayResponse, got {other:?}"),
        }

        let refused: &[(&str, String)] = &[
            (
                "duplicate key",
                format!(
                    r#"{{"type":"payResponse","id":1,"id":1,"minSendableMsat":1,"maxSendableMsat":2,"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "duplicate optional null key",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":2,"metadata":{valid_meta_json},"commentAllowed":null,"commentAllowed":10}}"#
                ),
            ),
            (
                "unknown field",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":2,"metadata":{valid_meta_json},"callback":"https://evil.example"}}"#
                ),
            ),
            (
                "cross-message field",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":2,"metadata":{valid_meta_json},"reason":"no"}}"#
                ),
            ),
            (
                "id above 2^53 - 1",
                format!(
                    r#"{{"type":"payResponse","id":{over_safe},"minSendableMsat":1,"maxSendableMsat":2,"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "maxSendableMsat above 2^53 - 1",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":{over_safe},"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "minSendableMsat zero",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":0,"maxSendableMsat":10,"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "minSendableMsat above maxSendableMsat",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":20,"maxSendableMsat":10,"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "negative number",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":-1,"maxSendableMsat":10,"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "fractional number",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1.5,"maxSendableMsat":10,"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "whole float 1.0",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1.0,"maxSendableMsat":10,"metadata":{valid_meta_json}}}"#
                ),
            ),
            (
                "commentAllowed over 1000",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":{valid_meta_json},"commentAllowed":1001}}"#
                ),
            ),
            (
                "metadata zero text/plain",
                r#"{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":"[[\"text/identifier\",\"alice@example.com\"]]"}"#
                    .to_string(),
            ),
            (
                "metadata two text/plain",
                r#"{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":"[[\"text/plain\",\"a\"],[\"text/plain\",\"b\"]]"}"#
                    .to_string(),
            ),
            (
                "metadata wrong tuple arity",
                r#"{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":"[[\"text/plain\",\"a\",\"extra\"]]"}"#
                    .to_string(),
            ),
            (
                "metadata over 4 KiB",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":{big_meta_json}}}"#
                ),
            ),
            (
                "payerData disallowed key email",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":{valid_meta_json},"payerData":{{"email":{{"mandatory":false}}}}}}"#
                ),
            ),
            (
                "payerData duplicate key",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":{valid_meta_json},"payerData":{{"name":{{"mandatory":true}},"name":{{"mandatory":false}}}}}}"#
                ),
            ),
            (
                "payerData field as array",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":{valid_meta_json},"payerData":{{"name":[true]}}}}"#
                ),
            ),
            (
                "payerData null field value",
                format!(
                    r#"{{"type":"payResponse","id":1,"minSendableMsat":1,"maxSendableMsat":10,"metadata":{valid_meta_json},"payerData":{{"name":null}}}}"#
                ),
            ),
        ];

        for (label, raw) in refused {
            assert!(
                parse_wallet_message(raw).is_err(),
                "expected refused payResponse ({label}): {raw}"
            );
        }
    }

    #[test]
    fn invoice_response_table() {
        let max_pr = format!("ln{}", "a".repeat(MAX_PAYMENT_REQUEST_BYTES - 2));
        let over_pr = format!("ln{}", "a".repeat(MAX_PAYMENT_REQUEST_BYTES - 1));
        let max_msg = "a".repeat(MAX_SUCCESS_MESSAGE_CHARS);
        let over_msg = "a".repeat(MAX_SUCCESS_MESSAGE_CHARS + 1);

        let accepted = [
            r#"{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc100n1p0abc"}"#.to_string(),
            format!(
                r#"{{"type":"invoiceResponse","id":2,"paymentRequest":"{max_pr}","successMessage":"{max_msg}"}}"#
            ),
            r#"{"type":"invoiceResponse","id":3,"paymentRequest":"lnbcrt1xyz","successMessage":null}"#
                .to_string(),
        ];
        for raw in &accepted {
            assert!(
                matches!(
                    parse_wallet_message(raw),
                    Ok(WalletMessage::InvoiceResponse(_))
                ),
                "expected accepted invoiceResponse: {raw}"
            );
        }

        let refused: &[(&str, String)] = &[
            (
                "upper-case paymentRequest",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"LNBC100N1P0ABC"}"#.to_string(),
            ),
            (
                "mixed-case paymentRequest",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc100N1"}"#.to_string(),
            ),
            (
                "non-ln prefix",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"bc100n1p0abc"}"#.to_string(),
            ),
            (
                "bare ln",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"ln"}"#.to_string(),
            ),
            (
                "non-alphanumeric in paymentRequest",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc100-abc"}"#.to_string(),
            ),
            (
                "paymentRequest over 4 KiB",
                format!(r#"{{"type":"invoiceResponse","id":1,"paymentRequest":"{over_pr}"}}"#),
            ),
            (
                "successMessage over 144 chars",
                format!(
                    r#"{{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc1abc","successMessage":"{over_msg}"}}"#
                ),
            ),
            (
                "successMessage empty",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc1abc","successMessage":""}"#
                    .to_string(),
            ),
            (
                "successMessage with newline control char",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc1abc","successMessage":"hi\nthere"}"#
                    .to_string(),
            ),
            (
                "successMessage with DEL control char",
                "{\"type\":\"invoiceResponse\",\"id\":1,\"paymentRequest\":\"lnbc1abc\",\"successMessage\":\"hi\x7f\"}"
                    .to_string(),
            ),
            (
                "duplicate key",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc1a","paymentRequest":"lnbc1b"}"#
                    .to_string(),
            ),
            (
                "unknown field successAction",
                r#"{"type":"invoiceResponse","id":1,"paymentRequest":"lnbc1a","successAction":{"tag":"url"}}"#
                    .to_string(),
            ),
        ];

        for (label, raw) in refused {
            assert!(
                parse_wallet_message(raw).is_err(),
                "expected refused invoiceResponse ({label}): {raw}"
            );
        }
    }

    #[test]
    fn error_and_general_message_table() {
        let max_reason = "e".repeat(MAX_ERROR_REASON_CHARS);
        let over_reason = "e".repeat(MAX_ERROR_REASON_CHARS + 1);

        let accepted = [
            r#"{"type":"error","id":1,"reason":"Amount out of range"}"#.to_string(),
            format!(r#"{{"type":"error","id":2,"reason":"{max_reason}"}}"#),
        ];
        for raw in &accepted {
            assert!(
                matches!(parse_wallet_message(raw), Ok(WalletMessage::Error(_))),
                "expected accepted error: {raw}"
            );
        }

        let refused: &[(&str, String)] = &[
            (
                "empty reason",
                r#"{"type":"error","id":1,"reason":""}"#.to_string(),
            ),
            (
                "reason over 144 chars",
                format!(r#"{{"type":"error","id":1,"reason":"{over_reason}"}}"#),
            ),
            (
                "reason with tab control char",
                r#"{"type":"error","id":1,"reason":"bad\treason"}"#.to_string(),
            ),
            (
                "reason with NUL control char",
                r#"{"type":"error","id":1,"reason":"bad\u0000reason"}"#.to_string(),
            ),
            ("unknown type", r#"{"type":"other","id":1}"#.to_string()),
            (
                "signed request after auth",
                r#"{"message":"{}","signature":"sig","pubkey":"02"}"#.to_string(),
            ),
            ("top-level array", r#"["error",1,"no"]"#.to_string()),
            (
                "duplicate type key",
                r#"{"type":"error","type":"error","id":1,"reason":"x"}"#.to_string(),
            ),
            (
                "negative id",
                r#"{"type":"error","id":-1,"reason":"x"}"#.to_string(),
            ),
            (
                "fractional id",
                r#"{"type":"error","id":1.5,"reason":"x"}"#.to_string(),
            ),
        ];

        for (label, raw) in refused {
            assert!(
                parse_wallet_message(raw).is_err(),
                "expected refused message ({label}): {raw}"
            );
        }
    }
}
