//! Narrow content parts, deterministic program values, and origin-tagged provider items.
//!
//! Only [`OpaqueProviderPayload`] intentionally holds untyped JSON; every other value in this
//! module has a fixed typed shape so invalid combinations are unrepresentable.

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};

use serde::ser::Error as _;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, Sha256Digest};

/// An image format accepted for user-attached image input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageMediaType {
    /// Portable Network Graphics.
    Png,
    /// JPEG.
    Jpeg,
    /// WebP.
    Webp,
}

impl ImageMediaType {
    /// Returns the MIME type used for inline data URLs.
    #[must_use]
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    /// Returns the lowercase canonical serialization name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }
}

impl fmt::Display for ImageMediaType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Metadata for a user-attached image stored in a session blob.
///
/// The raw image bytes live only in the content-addressed `blobs/<sha256>` file; this record is
/// the canonical event reference. `name` is an untrusted display-only filename.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImageRef {
    /// The SHA-256 digest of the raw image bytes.
    pub sha256: Sha256Digest,
    /// The validated image format.
    pub media_type: ImageMediaType,
    /// The exact byte length of the image, always greater than zero.
    pub bytes: NonZeroU64,
    /// The image width in pixels, always greater than zero.
    pub width: NonZeroU32,
    /// The image height in pixels, always greater than zero.
    pub height: NonZeroU32,
    /// An optional display-only filename; never interpreted as a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A single part of a user message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserContentPart {
    /// User text content.
    Text {
        /// The text of the part.
        text: String,
    },
    /// A user-attached image reference.
    Image(ImageRef),
}

/// A single part of an assistant message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantPart {
    /// Visible assistant text.
    Text {
        /// The text of the part.
        text: String,
    },
    /// Provider-hidden or provider-rendered reasoning text.
    Reasoning {
        /// The reasoning text of the part.
        text: String,
    },
}

/// A deterministic JSON-compatible value returned from a Python program.
///
/// Maps use [`BTreeMap`] for deterministic key ordering. A top-level Python `None` is represented
/// by the outer `None` (`Option<ProgramValue>`); a nested `None` is [`ProgramValue::Null`].
/// Non-finite floats cannot be represented in JSON and fail serialization instead of silently
/// becoming `null`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ProgramValue {
    /// Python `None` nested inside a list or map (the top-level `None` is the outer `Option`).
    Null,
    /// A boolean value.
    Bool(bool),
    /// A signed 64-bit integer value.
    Int(i64),
    /// A finite floating-point value.
    Float(f64),
    /// A UTF-8 string value.
    Str(String),
    /// A list value.
    List(Vec<Self>),
    /// A string-keyed map with deterministic ordering.
    Map(BTreeMap<String, Self>),
}

impl PartialEq for ProgramValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Int(left), Self::Int(right)) => left == right,
            (Self::Float(left), Self::Float(right)) => left == right,
            (Self::Str(left), Self::Str(right)) => left == right,
            (Self::List(left), Self::List(right)) => left == right,
            (Self::Map(left), Self::Map(right)) => left == right,
            _ => false,
        }
    }
}

impl Serialize for ProgramValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Int(value) => serializer.serialize_i64(*value),
            Self::Float(value) => {
                if !value.is_finite() {
                    return Err(S::Error::custom(
                        "non-finite float cannot be serialized as ProgramValue",
                    ));
                }
                serializer.serialize_f64(*value)
            }
            Self::Str(value) => serializer.serialize_str(value),
            Self::List(value) => value.serialize(serializer),
            Self::Map(value) => value.serialize(serializer),
        }
    }
}

/// An opaque provider payload kept verbatim for provider round-tripping.
///
/// This is one of the two intentional dynamic JSON sites in `harutal-core` (the other is
/// `SessionEvent::Unknown`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OpaqueProviderPayload(
    /// The provider-defined JSON payload.
    pub Value,
);

impl PartialEq for OpaqueProviderPayload {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl OpaqueProviderPayload {
    /// Borrows the underlying JSON value.
    #[must_use]
    pub const fn as_value(&self) -> &Value {
        &self.0
    }

    /// Consumes the payload and returns the underlying JSON value.
    #[must_use]
    pub fn into_value(self) -> Value {
        self.0
    }
}

impl From<Value> for OpaqueProviderPayload {
    fn from(value: Value) -> Self {
        Self(value)
    }
}

/// The origin identity tuple that binds provider items and stateful response chains.
///
/// Any change to provider, base URL, model, API protocol, system prompt hash, or generated SDK
/// hash invalidates previously stored opaque provider items.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OriginIdentity {
    /// The configured provider identifier.
    pub provider: ProviderId,
    /// The normalized provider base URL.
    pub base_url: BaseUrl,
    /// The configured model identifier.
    pub model: ModelId,
    /// The wire protocol used for the request.
    pub api: ApiProtocol,
    /// The SHA-256 digest of the rendered system prompt.
    pub prompt_sha256: Sha256Digest,
    /// The SHA-256 digest of the generated host-tool SDK.
    pub sdk_sha256: Sha256Digest,
}

/// An origin-tagged, opaque, non-tool-call provider output item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderItem {
    /// The origin identity under which the item was produced.
    pub origin: OriginIdentity,
    /// The opaque provider payload.
    pub payload: OpaqueProviderPayload,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::{NonZeroU32, NonZeroU64};

    use serde_json::json;

    use super::*;

    fn sample_digest() -> Sha256Digest {
        Sha256Digest::from_bytes(b"image-bytes")
    }

    fn sample_image() -> ImageRef {
        ImageRef {
            sha256: sample_digest(),
            media_type: ImageMediaType::Png,
            bytes: NonZeroU64::new(1234).unwrap(),
            width: NonZeroU32::new(640).unwrap(),
            height: NonZeroU32::new(480).unwrap(),
            name: Some("shot.png".to_owned()),
        }
    }

    #[test]
    fn image_media_type_serde_and_mime() {
        assert_eq!(
            serde_json::to_string(&ImageMediaType::Png).unwrap(),
            "\"png\""
        );
        assert_eq!(
            serde_json::to_string(&ImageMediaType::Jpeg).unwrap(),
            "\"jpeg\""
        );
        assert_eq!(
            serde_json::to_string(&ImageMediaType::Webp).unwrap(),
            "\"webp\""
        );
        assert_eq!(ImageMediaType::Png.mime_type(), "image/png");
        assert_eq!(ImageMediaType::Jpeg.mime_type(), "image/jpeg");
        assert_eq!(ImageMediaType::Webp.mime_type(), "image/webp");
        assert_eq!(ImageMediaType::Jpeg.to_string(), "jpeg");
        assert_eq!(
            serde_json::from_str::<ImageMediaType>("\"webp\"").unwrap(),
            ImageMediaType::Webp
        );
        assert!(serde_json::from_str::<ImageMediaType>("\"gif\"").is_err());
    }

    #[test]
    fn image_ref_serde_round_trip() {
        let image = sample_image();
        let value = serde_json::to_value(&image).unwrap();
        assert_eq!(
            value,
            json!({
                "sha256": image.sha256.to_hex(),
                "media_type": "png",
                "bytes": 1234,
                "width": 640,
                "height": 480,
                "name": "shot.png"
            })
        );
        let decoded: ImageRef = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, image);
    }

    #[test]
    fn image_ref_omits_absent_name() {
        let mut image = sample_image();
        image.name = None;
        let value = serde_json::to_value(&image).unwrap();
        assert!(value.get("name").is_none());
        let decoded: ImageRef = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, image);
    }

    #[test]
    fn image_ref_rejects_zero_dimensions_and_bytes() {
        let valid = serde_json::to_value(sample_image()).unwrap();
        for (field, zero) in [("bytes", 0), ("width", 0), ("height", 0)] {
            let mut invalid = valid.clone();
            invalid[field] = json!(zero);
            assert!(
                serde_json::from_value::<ImageRef>(invalid).is_err(),
                "expected zero {field} to be rejected"
            );
        }
        let mut missing = valid;
        missing.as_object_mut().unwrap().remove("bytes");
        assert!(serde_json::from_value::<ImageRef>(missing).is_err());
    }

    #[test]
    fn user_content_part_serde_round_trip() {
        let text = UserContentPart::Text {
            text: "hello".to_owned(),
        };
        let text_json = serde_json::to_value(&text).unwrap();
        assert_eq!(text_json, json!({ "type": "text", "text": "hello" }));
        assert_eq!(
            serde_json::from_value::<UserContentPart>(text_json).unwrap(),
            text
        );

        let image = UserContentPart::Image(sample_image());
        let image_json = serde_json::to_value(&image).unwrap();
        assert_eq!(image_json["type"], json!("image"));
        assert_eq!(image_json["sha256"], json!(sample_digest().to_hex()));
        assert_eq!(image_json["media_type"], json!("png"));
        assert_eq!(image_json["bytes"], json!(1234));
        assert_eq!(image_json["width"], json!(640));
        assert_eq!(image_json["height"], json!(480));
        assert_eq!(image_json["name"], json!("shot.png"));
        assert_eq!(
            serde_json::from_value::<UserContentPart>(image_json).unwrap(),
            image
        );
        assert!(serde_json::from_value::<UserContentPart>(json!({ "type": "audio" })).is_err());
    }

    #[test]
    fn assistant_part_serde_round_trip() {
        let text = AssistantPart::Text {
            text: "answer".to_owned(),
        };
        let reasoning = AssistantPart::Reasoning {
            text: "thinking".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(&text).unwrap(),
            json!({ "type": "text", "text": "answer" })
        );
        assert_eq!(
            serde_json::to_value(&reasoning).unwrap(),
            json!({ "type": "reasoning", "text": "thinking" })
        );
        assert_eq!(
            serde_json::from_value::<AssistantPart>(serde_json::to_value(&text).unwrap()).unwrap(),
            text
        );
        assert_eq!(
            serde_json::from_value::<AssistantPart>(serde_json::to_value(&reasoning).unwrap())
                .unwrap(),
            reasoning
        );
    }

    #[test]
    fn program_value_round_trips_every_variant() {
        let mut map = BTreeMap::new();
        map.insert("alpha".to_owned(), ProgramValue::Int(1));
        map.insert(
            "beta".to_owned(),
            ProgramValue::List(vec![
                ProgramValue::Bool(true),
                ProgramValue::Float(1.5),
                ProgramValue::Str("text".to_owned()),
                ProgramValue::Map(BTreeMap::new()),
            ]),
        );
        let values = vec![
            ProgramValue::Null,
            ProgramValue::Bool(false),
            ProgramValue::Int(i64::MIN),
            ProgramValue::Int(i64::MAX),
            ProgramValue::Float(0.0),
            ProgramValue::Float(-12.25),
            ProgramValue::Str("unicode \u{1f980}".to_owned()),
            ProgramValue::List(vec![]),
            ProgramValue::Map(map),
        ];
        for value in values {
            let encoded = serde_json::to_string(&value).unwrap();
            let decoded: ProgramValue = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, value);
        }
    }

    #[test]
    fn program_value_distinguishes_int_and_float_and_sorts_map_keys() {
        assert_eq!(serde_json::to_string(&ProgramValue::Int(1)).unwrap(), "1");
        assert_eq!(
            serde_json::to_string(&ProgramValue::Float(1.0)).unwrap(),
            "1.0"
        );
        let mut map = BTreeMap::new();
        map.insert("z".to_owned(), ProgramValue::Int(1));
        map.insert("a".to_owned(), ProgramValue::Int(2));
        map.insert("m".to_owned(), ProgramValue::Int(3));
        assert_eq!(
            serde_json::to_string(&ProgramValue::Map(map)).unwrap(),
            "{\"a\":2,\"m\":3,\"z\":1}"
        );
        let mut nested = BTreeMap::new();
        nested.insert("none".to_owned(), ProgramValue::Null);
        assert_eq!(
            serde_json::to_string(&ProgramValue::Map(nested)).unwrap(),
            "{\"none\":null}"
        );
        let int_value: ProgramValue = serde_json::from_str("1").unwrap();
        let float_value: ProgramValue = serde_json::from_str("1.0").unwrap();
        assert!(matches!(int_value, ProgramValue::Int(1)));
        assert!(matches!(float_value, ProgramValue::Float(value) if value == 1.0));
        assert_ne!(int_value, float_value);
    }

    #[test]
    fn program_value_optional_none_round_trips_as_null() {
        let none: Option<ProgramValue> = None;
        assert_eq!(serde_json::to_string(&none).unwrap(), "null");
        assert_eq!(
            serde_json::from_str::<Option<ProgramValue>>("null").unwrap(),
            None
        );
        let some = Some(ProgramValue::Str("value".to_owned()));
        let encoded = serde_json::to_string(&some).unwrap();
        assert_eq!(
            serde_json::from_str::<Option<ProgramValue>>(&encoded).unwrap(),
            some
        );
    }

    #[test]
    fn program_value_rejects_non_finite_floats() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let error = serde_json::to_string(&ProgramValue::Float(value)).unwrap_err();
            assert!(error.to_string().contains("non-finite"));
        }
    }

    #[test]
    fn origin_identity_and_provider_item_round_trip() {
        let origin = OriginIdentity {
            provider: ProviderId::try_new("deepseek".to_owned()).unwrap(),
            base_url: BaseUrl::parse("https://api.example.com/v1/").unwrap(),
            model: ModelId::try_new("model-x".to_owned()).unwrap(),
            api: ApiProtocol::Responses,
            prompt_sha256: Sha256Digest::from_bytes(b"prompt"),
            sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
        };
        let normalized_origin = OriginIdentity {
            base_url: BaseUrl::parse("https://api.example.com/v1").unwrap(),
            ..origin.clone()
        };
        assert_eq!(origin, normalized_origin);

        let payload = OpaqueProviderPayload::from(json!({
            "type": "reasoning",
            "encrypted_content": "opaque",
            "nested": { "phase": "commentary" }
        }));
        assert_eq!(payload.as_value()["type"], json!("reasoning"));
        let item = ProviderItem {
            origin: origin.clone(),
            payload: payload.clone(),
        };
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value["origin"]["provider"], json!("deepseek"));
        assert_eq!(value["origin"]["api"], json!("responses"));
        assert_eq!(value["payload"]["nested"]["phase"], json!("commentary"));
        let decoded: ProviderItem = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, item);
        assert_eq!(decoded.origin, origin);
        assert_eq!(payload.into_value()["encrypted_content"], json!("opaque"));
    }

    #[test]
    fn opaque_payload_is_transparent_json() {
        let payload = OpaqueProviderPayload::from(json!({ "any": [1, true, null] }));
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            "{\"any\":[1,true,null]}"
        );
        let decoded: OpaqueProviderPayload =
            serde_json::from_str("{\"any\":[1,true,null]}").unwrap();
        assert_eq!(decoded, payload);
    }
}
