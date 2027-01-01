//! Bounded conversion between core tool values and Monty boundary values.
//!
//! Monty values are untrusted: every conversion enforces a byte, node, and
//! nesting budget so a model program cannot make the host allocate unbounded
//! memory. Tool arguments and results are validated against the configured
//! control-message cap; program results are validated against the program
//! output cap.

use std::collections::BTreeMap;

use harutal_core::content::ProgramValue;
use harutal_core::error::{ToolError, ToolErrorRecord};
use harutal_core::ids::SessionId;
use harutal_core::ids::Sha256Digest;
use harutal_core::subagent::{
    BoardParticipation, DataPayloadRef, InlineDataPayload, SpawnSeedRequest,
};
use harutal_core::tools::{HostToolCall, HostToolOutput, ToolDescriptor};
use monty_types::{CallArgs, ExcType, MontyException, MontyObject, ObjectRef};
use serde_json::{Map, Value};
use thiserror::Error;

/// Maximum nesting depth accepted while converting a control message.
pub const CONTROL_MAX_DEPTH: usize = 64;

/// Maximum nesting depth accepted while converting a program result.
pub const OUTPUT_MAX_DEPTH: usize = 128;

/// Maximum nodes accepted while converting a control message.
pub const CONTROL_MAX_NODES: usize = 1_000_000;

/// Maximum nodes accepted while converting a program result.
pub const OUTPUT_MAX_NODES: usize = 2_000_000;

/// Conversion budgets for one untrusted Monty value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversionBounds {
    /// Maximum encoded JSON bytes allowed.
    pub max_bytes: u64,
    /// Maximum container nesting depth.
    pub max_depth: usize,
    /// Maximum visited value nodes.
    pub max_nodes: usize,
}

impl ConversionBounds {
    /// Bounds for one 16 MiB binding control message.
    #[must_use]
    pub const fn control(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            max_depth: CONTROL_MAX_DEPTH,
            max_nodes: CONTROL_MAX_NODES,
        }
    }

    /// Bounds for one program result within the configured output cap.
    #[must_use]
    pub const fn output(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            max_depth: OUTPUT_MAX_DEPTH,
            max_nodes: OUTPUT_MAX_NODES,
        }
    }
}

/// A conversion failure at the Monty boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConversionError {
    /// The value would encode to more bytes than allowed.
    #[error("value exceeds the {limit}-byte conversion budget")]
    SizeLimit {
        /// Maximum allowed bytes.
        limit: u64,
    },
    /// The value nests deeper than allowed.
    #[error("value exceeds the maximum nesting depth of {limit}")]
    DepthLimit {
        /// Maximum allowed depth.
        limit: usize,
    },
    /// The value contains more nodes than allowed.
    #[error("value exceeds the maximum node count of {limit}")]
    NodeLimit {
        /// Maximum allowed nodes.
        limit: usize,
    },
    /// The value has a Python type that has no JSON representation.
    #[error("unsupported Python value type '{type_name}'")]
    UnsupportedType {
        /// The Python type name reported by Monty.
        type_name: String,
    },
    /// A floating-point value is NaN or infinite.
    #[error("non-finite float cannot be converted")]
    NonFiniteFloat,
    /// An integer does not fit in the signed 64-bit boundary value.
    #[error("integer is outside the 64-bit range")]
    IntegerOutOfRange,
    /// A dict key is not a string.
    #[error("object keys must be strings")]
    NonStringKey,
    /// Two keyword arguments share a name.
    #[error("duplicate keyword argument '{name}'")]
    DuplicateKeyword {
        /// The repeated keyword name.
        name: String,
    },
    /// JSON serialization or deserialization failed.
    #[error("invalid serialized value: {0}")]
    InvalidValue(String),
    /// A Python value at `path` has no JSON representation.
    #[error("{path} {detail}")]
    InvalidJsonValue {
        /// Dotted/indexed path of the offending value.
        path: String,
        /// Human-readable detail, e.g. `is bytes, expected a JSON type`.
        detail: String,
    },
}

/// Positional and keyword arguments decoded from one Monty call.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallArguments {
    /// Positional arguments in call order.
    pub positional: Vec<Value>,
    /// Keyword arguments keyed by name.
    pub kwargs: BTreeMap<String, Value>,
}

impl CallArguments {
    /// Returns the encoded size of the combined positional and keyword arguments.
    ///
    /// # Errors
    ///
    /// Returns [`ConversionError::InvalidValue`] when JSON encoding fails.
    pub fn encoded_len(&self) -> Result<u64, ConversionError> {
        let mut root = Map::new();
        root.insert(
            "positional".to_owned(),
            Value::Array(self.positional.clone()),
        );
        root.insert(
            "kwargs".to_owned(),
            Value::Object(self.kwargs.clone().into_iter().collect()),
        );
        let encoded = serde_json::to_vec(&Value::Object(root))
            .map_err(|error| ConversionError::InvalidValue(error.to_string()))?;
        Ok(u64::try_from(encoded.len()).unwrap_or(u64::MAX))
    }
}

struct ConversionState {
    nodes: usize,
    estimated_bytes: u64,
    bounds: ConversionBounds,
}

impl ConversionState {
    fn new(bounds: ConversionBounds) -> Self {
        Self {
            nodes: 0,
            estimated_bytes: 0,
            bounds,
        }
    }

    fn visit(&mut self) -> Result<(), ConversionError> {
        self.nodes = self.nodes.saturating_add(1);
        if self.nodes > self.bounds.max_nodes {
            return Err(ConversionError::NodeLimit {
                limit: self.bounds.max_nodes,
            });
        }
        Ok(())
    }

    fn add_bytes(&mut self, bytes: u64) -> Result<(), ConversionError> {
        self.estimated_bytes = self.estimated_bytes.saturating_add(bytes);
        if self.estimated_bytes > self.bounds.max_bytes {
            return Err(ConversionError::SizeLimit {
                limit: self.bounds.max_bytes,
            });
        }
        Ok(())
    }
}

fn convert_ref(
    value: ObjectRef<'_>,
    depth: usize,
    state: &mut ConversionState,
) -> Result<Value, ConversionError> {
    if depth > state.bounds.max_depth {
        return Err(ConversionError::DepthLimit {
            limit: state.bounds.max_depth,
        });
    }
    state.visit()?;
    let type_name = value.type_name();
    match type_name {
        "NoneType" => {
            state.add_bytes(4)?;
            Ok(Value::Null)
        }
        "bool" => {
            let bool_value = value.as_bool().ok_or_else(|| {
                ConversionError::InvalidValue("bool value could not be read".to_owned())
            })?;
            state.add_bytes(5)?;
            Ok(Value::Bool(bool_value))
        }
        "int" => {
            let int_value = value.as_int().ok_or(ConversionError::IntegerOutOfRange)?;
            state.add_bytes(20)?;
            Ok(Value::Number(int_value.into()))
        }
        "float" => {
            let float_value = value.as_float().ok_or_else(|| {
                ConversionError::InvalidValue("float value could not be read".to_owned())
            })?;
            if !float_value.is_finite() {
                return Err(ConversionError::NonFiniteFloat);
            }
            let number =
                serde_json::Number::from_f64(float_value).ok_or(ConversionError::NonFiniteFloat)?;
            state.add_bytes(24)?;
            Ok(Value::Number(number))
        }
        "str" => {
            let text = value.as_str().ok_or_else(|| {
                ConversionError::InvalidValue("str value could not be read".to_owned())
            })?;
            let len = u64::try_from(text.len()).unwrap_or(u64::MAX);
            state.add_bytes(len.saturating_add(2))?;
            Ok(Value::String(text.to_owned()))
        }
        "list" | "tuple" => {
            let items = value
                .items()
                .ok_or_else(|| ConversionError::UnsupportedType {
                    type_name: type_name.to_owned(),
                })?;
            state.add_bytes(u64::try_from(items.len()).unwrap_or(u64::MAX))?;
            let mut converted = Vec::with_capacity(items.len());
            for item in items {
                converted.push(convert_ref(item, depth.saturating_add(1), state)?);
            }
            Ok(Value::Array(converted))
        }
        "dict" => {
            let pairs = value
                .pairs()
                .ok_or_else(|| ConversionError::UnsupportedType {
                    type_name: type_name.to_owned(),
                })?;
            let mut object = Map::new();
            for (key, item) in pairs {
                let key_text = key.as_str().ok_or(ConversionError::NonStringKey)?;
                let key_len = u64::try_from(key_text.len()).unwrap_or(u64::MAX);
                state.add_bytes(key_len.saturating_add(3))?;
                let converted = convert_ref(item, depth.saturating_add(1), state)?;
                object.insert(key_text.to_owned(), converted);
            }
            Ok(Value::Object(object))
        }
        other => Err(ConversionError::UnsupportedType {
            type_name: other.to_owned(),
        }),
    }
}

/// Validates that a Monty call argument is JSON-compatible, reporting the exact failing path
/// and runtime Python type for non-JSON values (`bytes`, `tuple`, `set`, callables, non-finite
/// floats, and non-string dict keys).
fn validate_json_argument(
    value: ObjectRef<'_>,
    path: &str,
    depth: usize,
    max_depth: usize,
) -> Result<(), ConversionError> {
    if depth > max_depth {
        return Err(ConversionError::DepthLimit { limit: max_depth });
    }
    let type_name = value.type_name();
    match type_name {
        "NoneType" | "bool" | "int" | "str" => Ok(()),
        "float" => {
            let Some(number) = value.as_float() else {
                return Err(ConversionError::InvalidJsonValue {
                    path: path.to_owned(),
                    detail: "is float, expected a JSON type".to_owned(),
                });
            };
            if !number.is_finite() {
                return Err(ConversionError::InvalidJsonValue {
                    path: path.to_owned(),
                    detail: "is a non-finite float, expected a JSON type".to_owned(),
                });
            }
            Ok(())
        }
        "list" => {
            let items = value
                .items()
                .ok_or_else(|| ConversionError::InvalidJsonValue {
                    path: path.to_owned(),
                    detail: "is list, expected a JSON type".to_owned(),
                })?;
            for (index, item) in items.into_iter().enumerate() {
                let child = format!("{path}[{index}]");
                validate_json_argument(item, &child, depth.saturating_add(1), max_depth)?;
            }
            Ok(())
        }
        "dict" => {
            let pairs = value
                .pairs()
                .ok_or_else(|| ConversionError::InvalidJsonValue {
                    path: path.to_owned(),
                    detail: "is dict, expected a JSON type".to_owned(),
                })?;
            for (key, item) in pairs {
                let Some(key_text) = key.as_str() else {
                    return Err(ConversionError::InvalidJsonValue {
                        path: path.to_owned(),
                        detail: format!(
                            "has a {} dict key, expected a JSON type (string keys only)",
                            key.type_name()
                        ),
                    });
                };
                let child = if key_text
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    && !key_text.is_empty()
                {
                    format!("{path}.{key_text}")
                } else {
                    format!("{path}[{key_text:?}]")
                };
                validate_json_argument(item, &child, depth.saturating_add(1), max_depth)?;
            }
            Ok(())
        }
        other => Err(ConversionError::InvalidJsonValue {
            path: path.to_owned(),
            detail: format!("is {other}, expected a JSON type"),
        }),
    }
}

/// Converts a Monty value into a JSON value within the given bounds.
///
/// # Errors
///
/// Returns [`ConversionError`] when the value contains an unsupported type,
/// non-finite float, out-of-range integer, non-string dict key, or exceeds a
/// conversion bound.
pub fn monty_to_json(
    value: &MontyObject,
    bounds: ConversionBounds,
) -> Result<Value, ConversionError> {
    let mut state = ConversionState::new(bounds);
    let converted = convert_ref(value.as_ref(), 0, &mut state)?;
    let encoded = serde_json::to_vec(&converted)
        .map_err(|error| ConversionError::InvalidValue(error.to_string()))?;
    let encoded_len = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
    if encoded_len > bounds.max_bytes {
        return Err(ConversionError::SizeLimit {
            limit: bounds.max_bytes,
        });
    }
    Ok(converted)
}

fn json_to_monty_inner(
    value: &Value,
    depth: usize,
    max_depth: usize,
) -> Result<MontyObject, ConversionError> {
    if depth > max_depth {
        return Err(ConversionError::DepthLimit { limit: max_depth });
    }
    match value {
        Value::Null => Ok(MontyObject::none()),
        Value::Bool(flag) => Ok(MontyObject::bool(*flag)),
        Value::Number(number) => {
            if let Some(int_value) = number.as_i64() {
                Ok(MontyObject::int(int_value))
            } else if let Some(unsigned) = number.as_u64() {
                let int_value =
                    i64::try_from(unsigned).map_err(|_error| ConversionError::IntegerOutOfRange)?;
                Ok(MontyObject::int(int_value))
            } else if let Some(float_value) = number.as_f64() {
                if !float_value.is_finite() {
                    return Err(ConversionError::NonFiniteFloat);
                }
                Ok(MontyObject::float(float_value))
            } else {
                Err(ConversionError::InvalidValue(
                    "number could not be converted".to_owned(),
                ))
            }
        }
        Value::String(text) => Ok(MontyObject::string(text.clone())),
        Value::Array(items) => {
            let mut converted = Vec::with_capacity(items.len());
            for item in items {
                converted.push(json_to_monty_inner(
                    item,
                    depth.saturating_add(1),
                    max_depth,
                )?);
            }
            Ok(MontyObject::list(converted))
        }
        Value::Object(map) => {
            let mut pairs = Vec::with_capacity(map.len());
            for (key, item) in map {
                pairs.push((
                    MontyObject::string(key.clone()),
                    json_to_monty_inner(item, depth.saturating_add(1), max_depth)?,
                ));
            }
            Ok(MontyObject::dict(pairs))
        }
    }
}

/// Converts a JSON value into a Monty value, bounded by nesting depth.
///
/// # Errors
///
/// Returns [`ConversionError`] when the value nests too deeply, contains a
/// non-finite number, or an unsigned integer outside the signed 64-bit range.
pub fn json_to_monty(value: &Value, max_depth: usize) -> Result<MontyObject, ConversionError> {
    json_to_monty_inner(value, 0, max_depth)
}

/// Maximum nesting depth accepted while converting stored memory JSON into a Monty input.
pub const MEMORY_VALUE_MAX_DEPTH: usize = 256;

/// Converts authoritative ordered memory entries into a Monty dict preserving top-level order.
///
/// # Errors
///
/// Returns [`ConversionError`] when a stored value cannot be represented as a Monty value.
pub fn memory_entries_to_monty(
    entries: &[harutal_core::memory::MemoryEntry],
) -> Result<MontyObject, ConversionError> {
    let mut pairs = Vec::with_capacity(entries.len());
    for entry in entries {
        let value = json_to_monty(&entry.value, MEMORY_VALUE_MAX_DEPTH)?;
        pairs.push((MontyObject::string(entry.key.as_str()), value));
    }
    Ok(MontyObject::dict(pairs))
}

/// Builds the hidden sync-feed inputs for `memory.session`: the authoritative state dict and a
/// fresh `memory` module whose `session` attribute holds an equivalent dict.
///
/// # Errors
///
/// Returns [`ConversionError`] when a stored value cannot be represented as a Monty value.
pub fn memory_sync_inputs(
    input: &harutal_core::memory::MemoryRunInput,
) -> Result<(MontyObject, MontyObject), ConversionError> {
    let state = memory_entries_to_monty(&input.entries)?;
    let module_state = memory_entries_to_monty(&input.entries)?;
    let module = MontyObject::module(
        "memory",
        monty_types::MontyUuid::from_u128(0x6d65_6d6f_7279),
        [(MontyObject::string("session"), module_state)],
    );
    Ok((state, module))
}

fn monty_memory_depth(value: ObjectRef<'_>) -> u64 {
    match value.type_name() {
        "list" => {
            1 + value
                .items()
                .map(|items| items.into_iter().map(monty_memory_depth).max().unwrap_or(0))
                .unwrap_or(0)
        }
        "dict" => {
            1 + value
                .pairs()
                .map(|pairs| {
                    pairs
                        .into_iter()
                        .map(|(_, item)| monty_memory_depth(item))
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0)
        }
        _ => 0,
    }
}

fn convert_memory_value(
    value: ObjectRef<'_>,
) -> Result<Value, harutal_core::memory::MemoryValueError> {
    use harutal_core::memory::MemoryValueError;
    match value.type_name() {
        "NoneType" => Ok(Value::Null),
        "bool" => value
            .as_bool()
            .map(Value::Bool)
            .ok_or(MemoryValueError::UnsupportedType),
        "int" => value
            .as_int()
            .map(|number| Value::Number(number.into()))
            .ok_or(MemoryValueError::UnsupportedType),
        "float" => {
            let number = value.as_float().ok_or(MemoryValueError::UnsupportedType)?;
            if !number.is_finite() {
                return Err(MemoryValueError::NonFiniteNumber);
            }
            serde_json::Number::from_f64(number)
                .map(Value::Number)
                .ok_or(MemoryValueError::NonFiniteNumber)
        }
        "str" => value
            .as_str()
            .map(|text| Value::String(text.to_owned()))
            .ok_or(MemoryValueError::UnsupportedType),
        "list" => {
            let items = value.items().ok_or(MemoryValueError::UnsupportedType)?;
            let mut array = Vec::with_capacity(items.len());
            for item in items {
                array.push(convert_memory_value(item)?);
            }
            Ok(Value::Array(array))
        }
        "dict" => {
            let pairs = value.pairs().ok_or(MemoryValueError::UnsupportedType)?;
            let mut object = Map::new();
            for (key, item) in pairs {
                let key_text = key.as_str().ok_or(MemoryValueError::NonStringKey)?;
                let converted = convert_memory_value(item)?;
                object.insert(key_text.to_owned(), converted);
            }
            Ok(Value::Object(object))
        }
        "cycle" => Err(MemoryValueError::Cycle),
        _ => Err(MemoryValueError::UnsupportedType),
    }
}

/// Converts the hidden capture-feed result into a typed [`harutal_core::memory::MemoryCapture`].
#[must_use]
pub fn monty_to_memory_capture(
    value: &MontyObject,
    max_depth: u32,
) -> harutal_core::memory::MemoryCapture {
    use harutal_core::memory::{
        MemoryCapture, MemoryEntry, MemoryKey, MemoryLimit, MemoryValueError,
    };
    let root = value.as_ref();
    if root.type_name() != "dict" {
        return MemoryCapture::NotADict;
    }
    let Some(pairs) = root.pairs() else {
        return MemoryCapture::NotADict;
    };
    if pairs
        .iter()
        .any(|(key, _)| key.as_str() == Some("__harutal_not_a_dict__"))
    {
        return MemoryCapture::NotADict;
    }
    let Some((_, inner)) = pairs
        .iter()
        .find(|(key, _)| key.as_str() == Some("__harutal_dict__"))
    else {
        return MemoryCapture::NotADict;
    };
    if inner.type_name() != "dict" {
        return MemoryCapture::NotADict;
    }
    let Some(entries_pairs) = inner.pairs() else {
        return MemoryCapture::NotADict;
    };
    let mut entries = Vec::with_capacity(entries_pairs.len());
    for (key, item) in entries_pairs {
        let Some(key_text) = key.as_str() else {
            return MemoryCapture::InvalidKey {
                label: None,
                error: harutal_core::memory::MemoryKeyError::NotAString,
            };
        };
        if key_text.is_empty() {
            return MemoryCapture::InvalidKey {
                label: Some(String::new()),
                error: harutal_core::memory::MemoryKeyError::Empty,
            };
        }
        let Ok(key) = MemoryKey::try_new(key_text.to_owned()) else {
            return MemoryCapture::InvalidKey {
                label: Some(harutal_core::memory::key_label_preview(key_text)),
                error: harutal_core::memory::MemoryKeyError::Empty,
            };
        };
        let depth = monty_memory_depth(item);
        let max_depth = u64::from(max_depth);
        if depth > max_depth {
            return MemoryCapture::LimitExceeded {
                limit: MemoryLimit::Depth,
                key: Some(key),
                actual: depth,
                max: max_depth,
            };
        }
        match convert_memory_value(item) {
            Ok(json_value) => entries.push(MemoryEntry {
                key,
                value: json_value,
            }),
            Err(error) => return MemoryCapture::InvalidValue { key, error },
        }
    }
    let _ = MemoryValueError::UnsupportedType;
    MemoryCapture::Entries(entries)
}

/// Converts a deterministic program value back into a Monty value.
#[must_use]
pub fn program_value_to_monty(value: &ProgramValue) -> MontyObject {
    match value {
        ProgramValue::Null => MontyObject::none(),
        ProgramValue::Bool(flag) => MontyObject::bool(*flag),
        ProgramValue::Int(int_value) => MontyObject::int(*int_value),
        ProgramValue::Float(float_value) => MontyObject::float(*float_value),
        ProgramValue::Str(text) => MontyObject::string(text.clone()),
        ProgramValue::List(items) => {
            MontyObject::list(items.iter().map(program_value_to_monty).collect::<Vec<_>>())
        }
        ProgramValue::Map(map) => MontyObject::dict(
            map.iter()
                .map(|(key, item)| {
                    (
                        MontyObject::string(key.clone()),
                        program_value_to_monty(item),
                    )
                })
                .collect::<Vec<_>>(),
        ),
    }
}

/// Converts a Monty result value into a bounded [`ProgramValue`].
///
/// Python None maps to the outer None; every other supported value maps to
/// Some(ProgramValue). The JSON encoding must fit within `bounds.max_bytes`.
///
/// # Errors
///
/// Returns [`ConversionError`] when the value contains an unsupported type,
/// non-finite float, out-of-range integer, non-string dict key, or exceeds a
/// conversion bound.
pub fn monty_to_program_value(
    value: &MontyObject,
    bounds: ConversionBounds,
) -> Result<Option<ProgramValue>, ConversionError> {
    if value.type_name() == "NoneType" {
        return Ok(None);
    }
    let json = monty_to_json(value, bounds)?;
    let program_value: ProgramValue = serde_json::from_value(json)
        .map_err(|error| ConversionError::InvalidValue(error.to_string()))?;
    Ok(Some(program_value))
}

/// Returns the exact JSON byte length of a program result value.
///
/// # Errors
///
/// Returns [`ConversionError::InvalidValue`] when serialization fails.
pub fn encoded_program_value_len(value: &Option<ProgramValue>) -> Result<u64, ConversionError> {
    let encoded = serde_json::to_vec(value)
        .map_err(|error| ConversionError::InvalidValue(error.to_string()))?;
    Ok(u64::try_from(encoded.len()).unwrap_or(u64::MAX))
}

/// Decodes Monty call arguments into bounded positional and keyword values.
///
/// # Errors
///
/// Returns [`ConversionError`] when an argument is unsupported or the combined
/// control message exceeds `max_bytes`.
pub fn call_args_to_json(
    args: &CallArgs,
    max_bytes: u64,
) -> Result<CallArguments, ConversionError> {
    let bounds = ConversionBounds::control(max_bytes);
    let mut state = ConversionState::new(bounds);
    let mut positional = Vec::new();
    for (index, arg) in args.args().enumerate() {
        validate_json_argument(arg, &format!("args[{index}]"), 0, bounds.max_depth)?;
        positional.push(convert_ref(arg, 0, &mut state)?);
    }
    let mut kwargs = BTreeMap::new();
    for (key, value) in args.kwargs() {
        let key_text = key.as_str().ok_or(ConversionError::NonStringKey)?;
        let key_len = u64::try_from(key_text.len()).unwrap_or(u64::MAX);
        state.add_bytes(key_len.saturating_add(3))?;
        validate_json_argument(value, key_text, 0, bounds.max_depth)?;
        let converted = convert_ref(value, 0, &mut state)?;
        if kwargs.insert(key_text.to_owned(), converted).is_some() {
            return Err(ConversionError::DuplicateKeyword {
                name: key_text.to_owned(),
            });
        }
    }
    let arguments = CallArguments { positional, kwargs };
    let encoded_len = arguments.encoded_len()?;
    if encoded_len > max_bytes {
        return Err(ConversionError::SizeLimit { limit: max_bytes });
    }
    Ok(arguments)
}

/// Validates and decodes one Monty tool call into a typed [`HostToolCall`].
///
/// Validation uses the shared SDK argument validator; unknown, missing,
/// positional, or mistyped arguments become catchable
/// [`ToolError::Validation`] errors before the host tool runs.
///
/// # Errors
///
/// Returns [`ToolError::Validation`] when the call does not match the
/// descriptor's keyword-only schema.
pub fn decode_tool_call(
    descriptor: &ToolDescriptor,
    arguments: &CallArguments,
) -> Result<HostToolCall, ToolError> {
    crate::sdk::validate_call(descriptor, &arguments.positional, &arguments.kwargs)?;
    let mut args = Map::new();
    for (key, value) in &arguments.kwargs {
        // Optional kwargs accept `None` as equivalent to omission (`sdk::validate_kwargs`),
        // so drop nulls before serde decoding: non-`Option` fields with `#[serde(default)]`
        // (like `board` and `workspace`) otherwise reject JSON `null`. Required parameters
        // (for example `set_result(value=None)`) keep explicit `null` values.
        if value.is_null()
            && descriptor
                .params
                .iter()
                .any(|param| !param.required && param.name == *key)
        {
            continue;
        }
        args.insert(key.clone(), value.clone());
    }
    let tool_name = descriptor.name.to_string();
    normalize_subagent_kwargs(&tool_name, &mut args)?;
    let mut call = Map::new();
    call.insert("tool".to_owned(), Value::String(tool_name));
    call.insert("args".to_owned(), Value::Object(args));
    serde_json::from_value(Value::Object(call)).map_err(|error| ToolError::Validation {
        message: format!(
            "arguments for {} did not match the tool schema: {error}",
            descriptor.name
        ),
    })
}

fn wrap_inline_payload(value: Value) -> Result<Value, ToolError> {
    let inline = InlineDataPayload::from_value(value).map_err(|error| ToolError::Validation {
        message: format!("failed to encode structured Python payload: {error}"),
    })?;
    let payload = DataPayloadRef::Inline(inline);
    serde_json::to_value(payload).map_err(|error| ToolError::Validation {
        message: format!("failed to wrap structured payload: {error}"),
    })
}

fn normalize_subagent_kwargs(
    tool_name: &str,
    args: &mut Map<String, Value>,
) -> Result<(), ToolError> {
    match tool_name {
        "agents.spawn_rlm" => {
            let context_supplied = args.get("context").is_some_and(|val| !val.is_null());
            if let Some(raw) = args.remove("context")
                && !raw.is_null()
            {
                args.insert("context".to_owned(), wrap_inline_payload(raw)?);
            }
            if let Some(board_val) = args.get("board").and_then(Value::as_bool) {
                let participation = BoardParticipation::from_bool(board_val);
                let serialized =
                    serde_json::to_value(participation).map_err(|error| ToolError::Validation {
                        message: format!("invalid board participation flag: {error}"),
                    })?;
                args.insert("board".to_owned(), serialized);
            }
            let fork = args
                .remove("fork")
                .and_then(|val| val.as_bool())
                .unwrap_or(false);
            let resume_raw = args.remove("resume").filter(|val| !val.is_null());
            let seed = match (fork, resume_raw) {
                (true, Some(_)) => {
                    return Err(ToolError::Validation {
                        message: "`fork=True` and `resume` are mutually exclusive".to_owned(),
                    });
                }
                (true, None) => SpawnSeedRequest::Fork,
                (false, None) => SpawnSeedRequest::Fresh,
                (false, Some(raw_id)) => {
                    // Parameters fixed at initial spawn are not silently ignored on `resume`.
                    // Explicit `None` values are stripped in `decode_tool_call` (and ignored
                    // here when called directly), so only non-null values are rejected.
                    for key in ["name", "role", "workspace", "board"] {
                        if args.get(key).is_some_and(|val| !val.is_null()) {
                            return Err(ToolError::Validation {
                                message: format!(
                                    "agents.spawn_rlm `{key}` is fixed at initial spawn and cannot be passed on `resume`; omit `{key}` (or pass None) — the child keeps its persisted `{key}`"
                                ),
                            });
                        }
                    }
                    if context_supplied {
                        return Err(ToolError::Validation {
                            message: "agents.spawn_rlm `context` is fixed at initial spawn and cannot be passed on `resume`; omit `context` (or pass None) so the child keeps its existing Python `context` variable, or start a fresh child with `context=`"
                                .to_owned(),
                        });
                    }
                    let child_session_id: SessionId =
                        serde_json::from_value(raw_id).map_err(|error| ToolError::Validation {
                            message: format!("invalid `resume` session id: {error}"),
                        })?;
                    SpawnSeedRequest::Resume { child_session_id }
                }
            };
            let serialized_seed =
                serde_json::to_value(seed).map_err(|error| ToolError::Validation {
                    message: format!("failed to encode subagent seed: {error}"),
                })?;
            args.insert("seed".to_owned(), serialized_seed);
            if let Some(timeout_val) = args.get("timeout_ms")
                && let Some(raw_ms) = timeout_val.as_i64()
                && raw_ms <= 0
            {
                return Err(ToolError::Validation {
                    message: "agents.spawn_rlm `timeout_ms` must be positive".to_owned(),
                });
            }
            if let Some(perm_val) = args.get("permissions")
                && perm_val.is_null()
            {
                args.remove("permissions");
            }
            if let Some(compact_val) = args.get("compact_handoff")
                && compact_val.is_null()
            {
                args.remove("compact_handoff");
            }
        }
        "agents.set_result" => {
            let raw = args.remove("value").unwrap_or(Value::Null);
            args.insert("value".to_owned(), wrap_inline_payload(raw)?);
        }
        "swarm.read" => {
            if let Some(for_me) = args.get("for_me")
                && for_me.is_null()
            {
                args.remove("for_me");
            }
            if let Some(reply_to) = args.get("reply_to")
                && reply_to.is_null()
            {
                args.remove("reply_to");
            }
        }
        "swarm.post" => {
            if let Some(reply_to) = args.get("reply_to")
                && reply_to.is_null()
            {
                args.remove("reply_to");
            }
        }
        _ => {}
    }
    Ok(())
}

/// Converts a typed host tool result into the Python-visible Monty value.
///
/// The outer `HostToolOutput` tag is removed so Python receives the result
/// object described by the tool descriptor. The encoded result must fit
/// within `max_bytes`.
///
/// # Errors
///
/// Returns [`ConversionError`] when serialization fails, the result exceeds
/// `max_bytes`, or the value cannot be represented as a Monty value.
pub fn host_output_to_monty(
    output: &HostToolOutput,
    max_bytes: u64,
) -> Result<MontyObject, ConversionError> {
    host_output_to_monty_with_blobs(output, max_bytes, |digest| {
        Err(ToolError::Io {
            message: format!("data blob {digest} could not be resolved"),
        })
    })
}

/// Converts a typed host tool result into a Python-visible Monty value, resolving any
/// `BlobStore`-backed [`DataPayloadRef`] fields into native Python values (ADR 0049).
///
/// # Errors
///
/// Returns [`ConversionError`] when serialization, blob resolution, or size/depth limits fail.
pub fn host_output_to_monty_with_blobs<F>(
    output: &HostToolOutput,
    max_bytes: u64,
    resolve_blob: F,
) -> Result<MontyObject, ConversionError>
where
    F: Fn(&Sha256Digest) -> Result<Value, ToolError>,
{
    let mut value = serde_json::to_value(output)
        .map_err(|error| ConversionError::InvalidValue(error.to_string()))?;
    let result = value.get_mut("result").ok_or_else(|| {
        ConversionError::InvalidValue("tool output has no result payload".to_owned())
    })?;
    if let HostToolOutput::AgentsGetResult(result_out) = output
        && let Value::Object(map) = result
    {
        let hydrated = match &result_out.data {
            None => Value::Null,
            Some(DataPayloadRef::Inline(inline)) => inline.value().clone(),
            Some(DataPayloadRef::Blob { digest, .. }) => resolve_blob(digest)
                .map_err(|error| ConversionError::InvalidValue(error.to_string()))?,
        };
        map.insert("data".to_owned(), hydrated);
    }
    let encoded = serde_json::to_vec(result)
        .map_err(|error| ConversionError::InvalidValue(error.to_string()))?;
    let encoded_len = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
    if encoded_len > max_bytes {
        return Err(ConversionError::SizeLimit { limit: max_bytes });
    }
    json_to_monty(result, CONTROL_MAX_DEPTH)
}

/// Encodes a typed [`ToolError`] as the deterministic message carried by a
/// catchable Python `Exception`.
///
/// Monty 1.7 cannot raise a user-defined exception class from the host, so the
/// wire record is encoded as `TOOL_ERROR` followed by compact JSON in the
/// exception message.
#[must_use]
pub fn tool_error_message(error: &ToolError) -> String {
    let record = error.to_wire_record();
    encode_tool_error_record(&record)
}

/// Encodes a wire error record as a deterministic Monty exception message.
#[must_use]
pub fn encode_tool_error_record(record: &ToolErrorRecord) -> String {
    match serde_json::to_string(record) {
        Ok(json) => format!("TOOL_ERROR {json}"),
        Err(_) => format!(
            "TOOL_ERROR {{\"code\":\"{}\",\"message\":\"{}\"}}",
            record.code,
            record.message.replace('"', "'")
        ),
    }
}

/// Converts a typed host tool error into the catchable Python exception raised
/// by a nested binding call.
///
/// Only `ToolCallLimit` is uncatchable; the runtime handles that terminal
/// condition itself instead of resuming the call with this exception.
#[must_use]
pub fn tool_error_to_monty_exception(error: &ToolError) -> MontyException {
    MontyException::new(ExcType::Exception, Some(tool_error_message(error)))
}

#[cfg(test)]
mod tests {
    use harutal_core::content::ProgramValue;
    use harutal_core::error::{ToolError, ToolErrorCode, ToolErrorRecord};
    use harutal_core::ids::{Sha256Digest, ToolName};
    use harutal_core::tools::{
        FsReadOutput, HostToolOutput, ParamSpec, ToolAnnotations, ToolDescriptor, ValueType,
    };
    use monty_types::{CallArgs, MontyObject};
    use serde_json::json;

    use super::*;
    use crate::limits::MAX_CONTROL_MESSAGE_BYTES;

    fn descriptor() -> ToolDescriptor {
        ToolDescriptor {
            name: ToolName::try_new("fs.read".to_owned()).unwrap(),
            display_name: "Read file".to_owned(),
            description: "Read a file".to_owned(),
            params: vec![ParamSpec {
                name: "path".to_owned(),
                ty: ValueType::Str,
                required: true,
                description: "Path".to_owned(),
            }],
            returns: ValueType::Any,
            annotations: ToolAnnotations::default(),
            version: "1".to_owned(),
        }
    }

    fn digest() -> Sha256Digest {
        Sha256Digest::from_bytes(b"test")
    }

    #[test]
    fn program_values_round_trip_through_monty() {
        let mut map = BTreeMap::new();
        map.insert("alpha".to_owned(), ProgramValue::Int(1));
        map.insert(
            "list".to_owned(),
            ProgramValue::List(vec![
                ProgramValue::Bool(true),
                ProgramValue::Float(1.5),
                ProgramValue::Str("unicode \u{1f980}".to_owned()),
            ]),
        );
        let values = [
            ProgramValue::Bool(false),
            ProgramValue::Int(i64::MIN),
            ProgramValue::Int(i64::MAX),
            ProgramValue::Float(0.0),
            ProgramValue::Float(-12.25),
            ProgramValue::Str("text".to_owned()),
            ProgramValue::List(vec![]),
            ProgramValue::Map(map),
        ];
        let bounds = ConversionBounds::output(1024 * 1024);
        for value in values {
            let monty = program_value_to_monty(&value);
            let back = monty_to_program_value(&monty, bounds).unwrap();
            assert_eq!(back, Some(value));
        }
    }

    #[test]
    fn python_none_maps_to_outer_none() {
        let bounds = ConversionBounds::output(1024);
        assert_eq!(
            monty_to_program_value(&MontyObject::none(), bounds).unwrap(),
            None
        );
        assert_eq!(
            encoded_program_value_len(&None).unwrap(),
            4,
            "null result encoding"
        );
    }

    #[test]
    fn unsupported_monty_values_are_rejected() {
        let bounds = ConversionBounds::output(1024 * 1024);
        assert_eq!(
            monty_to_program_value(&MontyObject::bytes(vec![1, 2, 3]), bounds),
            Err(ConversionError::UnsupportedType {
                type_name: "bytes".to_owned()
            })
        );
        assert_eq!(
            monty_to_program_value(&MontyObject::float(f64::NAN), bounds),
            Err(ConversionError::NonFiniteFloat)
        );
        let non_string_key = MontyObject::dict([(MontyObject::int(1), MontyObject::int(2))]);
        assert_eq!(
            monty_to_program_value(&non_string_key, bounds),
            Err(ConversionError::NonStringKey)
        );
    }

    #[test]
    fn conversion_enforces_depth_node_and_byte_bounds() {
        let nested =
            MontyObject::list([MontyObject::list([MontyObject::list([MontyObject::int(
                1,
            )])])]);
        let depth_bounds = ConversionBounds {
            max_bytes: 1024,
            max_depth: 1,
            max_nodes: 100,
        };
        assert_eq!(
            monty_to_program_value(&nested, depth_bounds),
            Err(ConversionError::DepthLimit { limit: 1 })
        );

        let node_bounds = ConversionBounds {
            max_bytes: 1024,
            max_depth: 10,
            max_nodes: 1,
        };
        assert_eq!(
            monty_to_program_value(&MontyObject::list([MontyObject::int(1)]), node_bounds),
            Err(ConversionError::NodeLimit { limit: 1 })
        );

        let byte_bounds = ConversionBounds {
            max_bytes: 4,
            max_depth: 10,
            max_nodes: 100,
        };
        assert_eq!(
            monty_to_program_value(&MontyObject::string("longer than four"), byte_bounds),
            Err(ConversionError::SizeLimit { limit: 4 })
        );
    }

    #[test]
    fn json_to_monty_rejects_unsigned_overflow_and_non_finite() {
        assert_eq!(
            json_to_monty(&json!(u64::MAX), 8),
            Err(ConversionError::IntegerOutOfRange)
        );
        assert_eq!(json_to_monty(&json!(1.5), 8), Ok(MontyObject::float(1.5)));
    }

    #[test]
    fn host_output_strips_tag_and_returns_inner_result() {
        let output = HostToolOutput::FsRead(FsReadOutput {
            content: "hello".to_owned(),
            start_line: 1,
            end_line: 1,
            total_lines: 1,
            truncated: false,
            sha256: digest(),
        });
        let monty = host_output_to_monty(&output, MAX_CONTROL_MESSAGE_BYTES).unwrap();
        let pairs = monty.as_ref().pairs().unwrap();
        let keys: Vec<&str> = pairs.iter().filter_map(|(key, _)| key.as_str()).collect();
        assert!(keys.contains(&"content"));
        assert!(keys.contains(&"sha256"));
        assert!(!keys.contains(&"tool"));
        assert!(!keys.contains(&"result"));
        assert_eq!(
            host_output_to_monty(&output, 8),
            Err(ConversionError::SizeLimit { limit: 8 })
        );
    }

    #[test]
    fn call_args_decode_positional_and_ordered_kwargs() {
        let mut args = CallArgs::new();
        args.push_arg(MontyObject::int(1));
        args.push_kwarg("path", MontyObject::string("src/lib.rs"));
        args.push_kwarg("limit", MontyObject::int(200));
        let decoded = call_args_to_json(&args, MAX_CONTROL_MESSAGE_BYTES).unwrap();
        assert_eq!(decoded.positional, vec![json!(1)]);
        assert_eq!(
            decoded.kwargs.get("path"),
            Some(&Value::String("src/lib.rs".to_owned()))
        );
        assert_eq!(decoded.kwargs.get("limit"), Some(&json!(200)));
        assert!(decoded.encoded_len().unwrap() > 0);
    }

    #[test]
    fn call_args_reject_oversized_control_messages() {
        let mut args = CallArgs::new();
        args.push_kwarg("path", MontyObject::string("x".repeat(100)));
        assert_eq!(
            call_args_to_json(&args, 16),
            Err(ConversionError::SizeLimit { limit: 16 })
        );
    }

    #[test]
    fn decode_tool_call_uses_shared_sdk_validator_and_builds_typed_call() {
        let descriptor = descriptor();
        let mut args = CallArgs::new();
        args.push_kwarg("path", MontyObject::string("src/lib.rs"));
        let arguments = call_args_to_json(&args, MAX_CONTROL_MESSAGE_BYTES).unwrap();
        let call = decode_tool_call(&descriptor, &arguments).unwrap();
        assert_eq!(call.tool_name().as_ref(), "fs.read");
        assert_eq!(
            call,
            HostToolCall::FsRead(harutal_core::tools::FsReadArgs {
                end_line: None,
                force: None,
                path: "src/lib.rs".to_owned(),
                offset: None,
                limit: None,
            })
        );

        let mut positional = CallArgs::new();
        positional.push_arg(MontyObject::dict([(
            MontyObject::string("path"),
            MontyObject::string("x"),
        )]));
        let arguments = call_args_to_json(&positional, MAX_CONTROL_MESSAGE_BYTES).unwrap();
        let error = decode_tool_call(&descriptor, &arguments).unwrap_err();
        assert!(matches!(error, ToolError::Validation { .. }));

        let mut unknown = CallArgs::new();
        unknown.push_kwarg("path", MontyObject::string("x"));
        unknown.push_kwarg("nope", MontyObject::int(1));
        let arguments = call_args_to_json(&unknown, MAX_CONTROL_MESSAGE_BYTES).unwrap();
        let error = decode_tool_call(&descriptor, &arguments).unwrap_err();
        assert!(matches!(error, ToolError::Validation { .. }));
    }

    #[test]
    fn call_args_validation_reports_path_and_python_type_for_non_json_values() {
        let mut args = CallArgs::new();
        args.push_kwarg(
            "context",
            MontyObject::dict([(
                MontyObject::string("rows"),
                MontyObject::list([
                    MontyObject::int(1),
                    MontyObject::dict([(
                        MontyObject::string("data"),
                        MontyObject::bytes(vec![1, 2, 3]),
                    )]),
                ]),
            )]),
        );
        let error = call_args_to_json(&args, MAX_CONTROL_MESSAGE_BYTES).unwrap_err();
        assert_eq!(
            error.to_string(),
            "context.rows[1].data is bytes, expected a JSON type"
        );

        let mut nan = CallArgs::new();
        nan.push_kwarg("value", MontyObject::float(f64::NAN));
        let error = call_args_to_json(&nan, MAX_CONTROL_MESSAGE_BYTES).unwrap_err();
        assert_eq!(
            error.to_string(),
            "value is a non-finite float, expected a JSON type"
        );

        let mut key = CallArgs::new();
        key.push_kwarg(
            "value",
            MontyObject::dict([(MontyObject::int(1), MontyObject::int(2))]),
        );
        let error = call_args_to_json(&key, MAX_CONTROL_MESSAGE_BYTES).unwrap_err();
        assert!(
            error.to_string().contains("value has a int dict key"),
            "{error}"
        );

        let mut positional = CallArgs::new();
        positional.push_arg(MontyObject::bytes(vec![1]));
        let error = call_args_to_json(&positional, MAX_CONTROL_MESSAGE_BYTES).unwrap_err();
        assert_eq!(error.to_string(), "args[0] is bytes, expected a JSON type");
    }

    #[test]
    fn call_args_validation_accepts_json_compatible_values() {
        let mut args = CallArgs::new();
        args.push_kwarg(
            "value",
            MontyObject::dict([
                (MontyObject::string("none"), MontyObject::none()),
                (MontyObject::string("flag"), MontyObject::bool(true)),
                (MontyObject::string("n"), MontyObject::int(42)),
                (MontyObject::string("f"), MontyObject::float(1.5)),
                (MontyObject::string("s"), MontyObject::string("ok")),
                (
                    MontyObject::string("list"),
                    MontyObject::list([MontyObject::int(1), MontyObject::none()]),
                ),
            ]),
        );
        let decoded = call_args_to_json(&args, MAX_CONTROL_MESSAGE_BYTES).unwrap();
        assert_eq!(
            decoded.kwargs.get("value"),
            Some(&json!({
                "none": null,
                "flag": true,
                "n": 42,
                "f": 1.5,
                "s": "ok",
                "list": [1, null],
            }))
        );
    }

    #[test]
    fn tool_errors_encode_deterministic_wire_records() {
        let record = ToolErrorRecord {
            code: ToolErrorCode::Validation,
            message: "bad argument".to_owned(),
            details: None,
        };
        assert_eq!(
            encode_tool_error_record(&record),
            "TOOL_ERROR {\"code\":\"VALIDATION\",\"message\":\"bad argument\"}"
        );
        let error = ToolError::ToolCallLimit { limit: 7 };
        let message = tool_error_message(&error);
        assert!(message.starts_with("TOOL_ERROR "));
        assert!(message.contains("\"code\":\"TOOL_CALL_LIMIT\""));
        let exception = tool_error_to_monty_exception(&error);
        assert_eq!(exception.exc_type(), monty_types::ExcType::Exception);
        assert_eq!(exception.message(), Some(message.as_str()));
    }

    const SWARM_POST_UUID: &str = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11";

    fn phase2b_param(name: &str, ty: ValueType, required: bool) -> ParamSpec {
        ParamSpec {
            name: name.to_owned(),
            ty,
            required,
            description: format!("Phase 2b parameter `{name}`."),
        }
    }

    fn phase2b_descriptor(name: &str, params: Vec<ParamSpec>) -> ToolDescriptor {
        ToolDescriptor {
            name: ToolName::try_new(name.to_owned()).unwrap(),
            display_name: name.to_owned(),
            description: format!("Phase 2b descriptor for {name}."),
            params,
            returns: ValueType::Any,
            annotations: ToolAnnotations::default(),
            version: "1".to_owned(),
        }
    }

    fn spawn_rlm_phase2b_descriptor() -> ToolDescriptor {
        phase2b_descriptor(
            "agents.spawn_rlm",
            vec![
                phase2b_param("prompt", ValueType::Str, true),
                phase2b_param("name", ValueType::Str, false),
                phase2b_param("role", ValueType::Str, false),
                phase2b_param("context", ValueType::Any, false),
                phase2b_param("fork", ValueType::Bool, false),
                phase2b_param("board", ValueType::Bool, false),
                phase2b_param("resume", ValueType::Str, false),
                phase2b_param("permissions", ValueType::Str, false),
                phase2b_param("compact_handoff", ValueType::Bool, false),
                phase2b_param("max_steps", ValueType::Int, false),
                phase2b_param("timeout_ms", ValueType::Int, false),
                phase2b_param("workspace", ValueType::Str, false),
                phase2b_param("model", ValueType::Str, false),
                phase2b_param("reasoning", ValueType::Str, false),
            ],
        )
    }

    #[test]
    fn spawn_rlm_null_optional_kwargs_match_omission() {
        let omitted = spawn_with_kwargs(&[]);
        let all_none = spawn_with_kwargs(&[
            ("name", MontyObject::none()),
            ("role", MontyObject::none()),
            ("context", MontyObject::none()),
            ("model", MontyObject::none()),
            ("reasoning", MontyObject::none()),
            ("workspace", MontyObject::none()),
            ("board", MontyObject::none()),
            ("permissions", MontyObject::none()),
            ("compact_handoff", MontyObject::none()),
            ("max_steps", MontyObject::none()),
            ("timeout_ms", MontyObject::none()),
        ]);
        assert_eq!(all_none, omitted);
        assert_eq!(omitted.board, BoardParticipation::from_bool(true));
        assert_eq!(
            omitted.workspace,
            harutal_core::subagent::WorkspaceRequest::Inherit
        );

        // Explicit non-null values still override defaults.
        let explicit = spawn_with_kwargs(&[
            ("board", MontyObject::bool(false)),
            ("workspace", MontyObject::string("worktree")),
        ]);
        assert_eq!(explicit.board, BoardParticipation::from_bool(false));
        assert_eq!(
            explicit.workspace,
            harutal_core::subagent::WorkspaceRequest::Worktree
        );
    }

    #[test]
    fn spawn_rlm_resume_rejects_initial_only_kwargs_but_accepts_none() {
        let resume_id = "01900000-0000-7000-8000-000000000001";
        for (key, value) in [
            ("name", MontyObject::string("other-name")),
            ("role", MontyObject::string("other-role")),
            ("workspace", MontyObject::string("worktree")),
            ("board", MontyObject::bool(false)),
            ("context", MontyObject::string("new-context")),
        ] {
            let mut args = CallArgs::new();
            args.push_kwarg("prompt", MontyObject::string("follow up"));
            args.push_kwarg("resume", MontyObject::string(resume_id));
            args.push_kwarg(key, value);
            let error = decode_monty_call(&spawn_rlm_phase2b_descriptor(), &args).unwrap_err();
            assert!(
                matches!(&error, ToolError::Validation { message } if message.contains(key)),
                "expected validation naming `{key}` on resume, got {error:?}"
            );
        }

        // Passing explicit None for those kwargs on resume is equivalent to omitting them.
        let mut ok_args = CallArgs::new();
        ok_args.push_kwarg("prompt", MontyObject::string("follow up"));
        ok_args.push_kwarg("resume", MontyObject::string(resume_id));
        ok_args.push_kwarg("board", MontyObject::none());
        ok_args.push_kwarg("workspace", MontyObject::none());
        ok_args.push_kwarg("context", MontyObject::none());
        ok_args.push_kwarg("role", MontyObject::none());
        match decode_monty_call(&spawn_rlm_phase2b_descriptor(), &ok_args).unwrap() {
            HostToolCall::AgentsSpawnRlm(spawn) => {
                assert!(matches!(spawn.seed, SpawnSeedRequest::Resume { .. }));
            }
            other => panic!("expected AgentsSpawnRlm call, got {other:?}"),
        }
    }

    #[test]
    fn required_null_value_param_is_not_stripped() {
        let descriptor = phase2b_descriptor(
            "agents.set_result",
            vec![phase2b_param("value", ValueType::Any, true)],
        );
        let mut args = CallArgs::new();
        args.push_kwarg("value", MontyObject::none());
        match decode_monty_call(&descriptor, &args).unwrap() {
            HostToolCall::AgentsSetResult(set_result) => {
                assert_eq!(set_result.value.inline_value(), Some(&Value::Null));
            }
            other => panic!("expected AgentsSetResult call, got {other:?}"),
        }
    }

    fn swarm_post_phase2b_descriptor() -> ToolDescriptor {
        phase2b_descriptor(
            "swarm.post",
            vec![
                phase2b_param("body", ValueType::Str, true),
                phase2b_param("reply_to", ValueType::Str, false),
            ],
        )
    }

    fn swarm_read_phase2b_descriptor() -> ToolDescriptor {
        phase2b_descriptor(
            "swarm.read",
            vec![
                phase2b_param("since_seq", ValueType::Int, false),
                phase2b_param("limit", ValueType::Int, false),
                phase2b_param("for_me", ValueType::Bool, false),
                phase2b_param("reply_to", ValueType::Str, false),
            ],
        )
    }

    fn decode_monty_call(
        descriptor: &ToolDescriptor,
        args: &CallArgs,
    ) -> Result<HostToolCall, ToolError> {
        let arguments = call_args_to_json(args, MAX_CONTROL_MESSAGE_BYTES).unwrap();
        decode_tool_call(descriptor, &arguments)
    }

    fn spawn_with_kwargs(pairs: &[(&str, MontyObject)]) -> harutal_core::tools::AgentsSpawnRlmArgs {
        let mut args = CallArgs::new();
        args.push_kwarg("prompt", MontyObject::string("do the task"));
        for (key, value) in pairs {
            args.push_kwarg(key, value.clone());
        }
        match decode_monty_call(&spawn_rlm_phase2b_descriptor(), &args).unwrap() {
            HostToolCall::AgentsSpawnRlm(spawn) => spawn,
            other => panic!("expected AgentsSpawnRlm call, got {other:?}"),
        }
    }

    fn read_swarm_with_kwargs(pairs: &[(&str, MontyObject)]) -> harutal_core::tools::SwarmReadArgs {
        let mut args = CallArgs::new();
        for (key, value) in pairs {
            args.push_kwarg(key, value.clone());
        }
        match decode_monty_call(&swarm_read_phase2b_descriptor(), &args).unwrap() {
            HostToolCall::SwarmRead(read) => read,
            other => panic!("expected SwarmRead call, got {other:?}"),
        }
    }

    fn post_swarm_with_kwargs(pairs: &[(&str, MontyObject)]) -> harutal_core::tools::SwarmPostArgs {
        let mut args = CallArgs::new();
        args.push_kwarg("body", MontyObject::string("hello board"));
        for (key, value) in pairs {
            args.push_kwarg(key, value.clone());
        }
        match decode_monty_call(&swarm_post_phase2b_descriptor(), &args).unwrap() {
            HostToolCall::SwarmPost(post) => post,
            other => panic!("expected SwarmPost call, got {other:?}"),
        }
    }

    #[test]
    fn spawn_rlm_role_decodes_trimmed_null_and_omitted() {
        let trimmed = spawn_with_kwargs(&[("role", MontyObject::string("  ui-shell  "))]);
        assert_eq!(
            trimmed.role.as_ref().map(|role| role.as_ref()),
            Some("ui-shell")
        );

        let explicit_null = spawn_with_kwargs(&[("role", MontyObject::none())]);
        assert_eq!(explicit_null.role, None);

        let omitted = spawn_with_kwargs(&[]);
        assert_eq!(omitted.role, None);
    }

    #[test]
    fn spawn_rlm_compact_handoff_null_and_role_left_intact_by_normalizer() {
        assert!(!spawn_with_kwargs(&[]).compact_handoff);
        assert!(!spawn_with_kwargs(&[("compact_handoff", MontyObject::none())]).compact_handoff);
        assert!(spawn_with_kwargs(&[("compact_handoff", MontyObject::bool(true))]).compact_handoff);

        let mut args = Map::new();
        args.insert("prompt".to_owned(), json!("task"));
        args.insert("role".to_owned(), Value::Null);
        args.insert("compact_handoff".to_owned(), Value::Null);
        normalize_subagent_kwargs("agents.spawn_rlm", &mut args).unwrap();
        assert_eq!(args.get("role"), Some(&Value::Null));
        assert!(!args.contains_key("compact_handoff"));
    }

    #[test]
    fn spawn_rlm_invalid_role_values_fail_with_validation_error() {
        let too_long = "x".repeat(121);
        for invalid in [
            "a\nb".to_owned(),
            too_long,
            String::new(),
            "a\x01b".to_owned(),
        ] {
            let mut args = CallArgs::new();
            args.push_kwarg("prompt", MontyObject::string("task"));
            args.push_kwarg("role", MontyObject::string(invalid.clone()));
            let error = decode_monty_call(&spawn_rlm_phase2b_descriptor(), &args).unwrap_err();
            assert!(
                matches!(error, ToolError::Validation { .. }),
                "expected validation error for {invalid:?}, got {error:?}"
            );
        }
    }

    #[test]
    fn swarm_read_for_me_decodes_true_null_and_omitted() {
        assert!(read_swarm_with_kwargs(&[("for_me", MontyObject::bool(true))]).for_me);
        assert!(!read_swarm_with_kwargs(&[("for_me", MontyObject::none())]).for_me);
        assert!(!read_swarm_with_kwargs(&[]).for_me);
    }

    #[test]
    fn swarm_read_reply_to_decodes_uuid_null_and_omitted() {
        let with_id = read_swarm_with_kwargs(&[
            ("since_seq", MontyObject::int(3)),
            ("limit", MontyObject::int(10)),
            ("reply_to", MontyObject::string(SWARM_POST_UUID)),
        ]);
        assert_eq!(with_id.since_seq.map(|seq| seq.0), Some(3));
        assert_eq!(with_id.limit.map(|limit| limit.get()), Some(10));
        assert_eq!(
            with_id
                .reply_to
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some(SWARM_POST_UUID)
        );

        assert!(
            read_swarm_with_kwargs(&[("reply_to", MontyObject::none())])
                .reply_to
                .is_none()
        );
        assert!(read_swarm_with_kwargs(&[]).reply_to.is_none());
    }

    #[test]
    fn swarm_post_reply_to_decodes_uuid_null_and_omitted() {
        let with_id = post_swarm_with_kwargs(&[("reply_to", MontyObject::string(SWARM_POST_UUID))]);
        assert_eq!(
            with_id
                .reply_to
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some(SWARM_POST_UUID)
        );

        assert!(
            post_swarm_with_kwargs(&[("reply_to", MontyObject::none())])
                .reply_to
                .is_none()
        );
        assert!(post_swarm_with_kwargs(&[]).reply_to.is_none());
    }

    #[test]
    fn normalize_subagent_kwargs_removes_null_swarm_optional_fields() {
        let mut read_nulls = Map::from_iter([
            ("for_me".to_owned(), Value::Null),
            ("reply_to".to_owned(), Value::Null),
            ("limit".to_owned(), json!(25)),
        ]);
        normalize_subagent_kwargs("swarm.read", &mut read_nulls).unwrap();
        assert!(!read_nulls.contains_key("for_me"));
        assert!(!read_nulls.contains_key("reply_to"));
        assert_eq!(read_nulls.get("limit"), Some(&json!(25)));

        let mut read_values = Map::from_iter([
            ("for_me".to_owned(), json!(true)),
            ("reply_to".to_owned(), json!(SWARM_POST_UUID)),
        ]);
        normalize_subagent_kwargs("swarm.read", &mut read_values).unwrap();
        assert_eq!(read_values.get("for_me"), Some(&json!(true)));
        assert_eq!(read_values.get("reply_to"), Some(&json!(SWARM_POST_UUID)));

        let mut post_null = Map::from_iter([
            ("body".to_owned(), json!("hi")),
            ("reply_to".to_owned(), Value::Null),
        ]);
        normalize_subagent_kwargs("swarm.post", &mut post_null).unwrap();
        assert!(!post_null.contains_key("reply_to"));
        assert_eq!(post_null.get("body"), Some(&json!("hi")));

        let mut post_value = Map::from_iter([
            ("body".to_owned(), json!("hi")),
            ("reply_to".to_owned(), json!(SWARM_POST_UUID)),
        ]);
        normalize_subagent_kwargs("swarm.post", &mut post_value).unwrap();
        assert_eq!(post_value.get("reply_to"), Some(&json!(SWARM_POST_UUID)));
    }
}
