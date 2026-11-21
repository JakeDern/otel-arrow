// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Handles mapping attributes defined in a resolved registry to a KeyValue pair for a otlp signal

use crate::receivers::traffic_generator::otap_batch::AttrValue;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
use rand::Rng;
use rand::seq::IndexedRandom;
use weaver_resolved_schema::v1::attribute::Attribute;
use weaver_semconv::v1::attribute::ValueSpec;
use weaver_semconv::v1::attribute::{
    AttributeType, Examples, PrimitiveOrArrayTypeSpec, TemplateTypeSpec,
};

/// Pick a scalar [`AttrValue`] for `attribute`, borrowing string examples
/// directly from the registry, or return `None` when the attribute is
/// array-valued.
///
/// The value choices match [`get_attribute_name_value`] exactly for every
/// scalar shape: the same examples are considered and the same random
/// selection (via `rng`) is made. Callers handle the `None` (array) case by
/// falling back to [`get_attribute_name_value`] and appending the resulting
/// prost `KeyValue`. Keeping arrays on that path avoids duplicating the array
/// encoding here while removing the per-attribute `KeyValue` allocation for the
/// common scalar attributes.
pub(super) fn get_scalar_attribute_value<'a, R: Rng + ?Sized>(
    attribute: &'a Attribute,
    rng: &mut R,
) -> Option<AttrValue<'a>> {
    let value_spec = |v: &'a ValueSpec| match v {
        ValueSpec::Int(i) => AttrValue::Int(*i),
        ValueSpec::Double(d) => AttrValue::Double(f64::from(*d)),
        ValueSpec::String(s) => AttrValue::Str(s.as_str()),
        ValueSpec::Bool(b) => AttrValue::Bool(*b),
    };
    match &attribute.r#type {
        AttributeType::PrimitiveOrArray(primitive_or_array) => match primitive_or_array {
            PrimitiveOrArrayTypeSpec::Boolean => Some(AttrValue::Bool(true)),
            PrimitiveOrArrayTypeSpec::Int => Some(match &attribute.examples {
                Some(Examples::Int(i)) => AttrValue::Int(*i),
                Some(Examples::Ints(ints)) => AttrValue::Int(*ints.choose(rng).unwrap_or(&42)),
                _ => AttrValue::Int(42),
            }),
            PrimitiveOrArrayTypeSpec::Double => Some(match &attribute.examples {
                Some(Examples::Double(d)) => AttrValue::Double(f64::from(*d)),
                Some(Examples::Doubles(doubles)) => {
                    AttrValue::Double(f64::from(*doubles.choose(rng).unwrap_or(&(3.13).into())))
                }
                _ => AttrValue::Double(3.13),
            }),
            PrimitiveOrArrayTypeSpec::String => Some(match &attribute.examples {
                Some(Examples::String(s)) => AttrValue::Str(s.as_str()),
                Some(Examples::Strings(strings)) => strings
                    .choose(rng)
                    .map_or(AttrValue::Str("value"), |s| AttrValue::Str(s.as_str())),
                _ => AttrValue::Str("value"),
            }),
            PrimitiveOrArrayTypeSpec::Any => match &attribute.examples {
                Some(Examples::Bool(b)) => Some(AttrValue::Bool(*b)),
                Some(Examples::Bools(booleans)) => {
                    Some(AttrValue::Bool(*booleans.choose(rng).unwrap_or(&true)))
                }
                Some(Examples::Int(i)) => Some(AttrValue::Int(*i)),
                Some(Examples::Ints(ints)) => {
                    Some(AttrValue::Int(*ints.choose(rng).unwrap_or(&42)))
                }
                Some(Examples::Double(d)) => Some(AttrValue::Double(f64::from(*d))),
                Some(Examples::Doubles(doubles)) => Some(AttrValue::Double(f64::from(
                    *doubles.choose(rng).unwrap_or(&(3.13).into()),
                ))),
                Some(Examples::String(s)) => Some(AttrValue::Str(s.as_str())),
                Some(Examples::Strings(strings)) => Some(
                    strings
                        .choose(rng)
                        .map_or(AttrValue::Str("value"), |s| AttrValue::Str(s.as_str())),
                ),
                Some(Examples::Any(any)) => Some(value_spec(any)),
                Some(Examples::Anys(anys)) => {
                    Some(anys.choose(rng).map_or(AttrValue::Str("value"), value_spec))
                }
                // Array-shaped Any examples fall back to the KeyValue path.
                Some(
                    Examples::ListOfBools(_)
                    | Examples::ListOfInts(_)
                    | Examples::ListOfDoubles(_)
                    | Examples::ListOfStrings(_),
                ) => None,
                // Fallback to a default scalar value, matching get_attribute_name_value.
                None => Some(AttrValue::Str("value")),
            },
            // Array primitive types are always array-valued.
            PrimitiveOrArrayTypeSpec::Booleans
            | PrimitiveOrArrayTypeSpec::Ints
            | PrimitiveOrArrayTypeSpec::Doubles
            | PrimitiveOrArrayTypeSpec::Strings => None,
        },
        AttributeType::Enum { members, .. } => Some(value_spec(&members[0].value)),
        AttributeType::Template(template_type_spec) => match template_type_spec {
            TemplateTypeSpec::String => Some(AttrValue::Str("template_value")),
            TemplateTypeSpec::Int => Some(AttrValue::Int(42)),
            TemplateTypeSpec::Double => Some(AttrValue::Double(3.13)),
            TemplateTypeSpec::Boolean => Some(AttrValue::Bool(true)),
            TemplateTypeSpec::Any => Some(AttrValue::Str("template_any_value")),
            // Array template types are array-valued.
            TemplateTypeSpec::Strings
            | TemplateTypeSpec::Ints
            | TemplateTypeSpec::Doubles
            | TemplateTypeSpec::Booleans => None,
        },
    }
}

/// For the given attribute, return a name/value pair.
/// Values are generated based on the attribute type and examples where possible.
#[must_use]
pub fn get_attribute_name_value(attribute: &Attribute) -> KeyValue {
    let mut rng = rand::rng();
    let name = attribute.name.clone();
    match &attribute.r#type {
        AttributeType::PrimitiveOrArray(primitive_or_array) => {
            let value = match primitive_or_array {
                PrimitiveOrArrayTypeSpec::Boolean => AnyValue::new_bool(true),
                PrimitiveOrArrayTypeSpec::Int => match &attribute.examples {
                    Some(Examples::Int(i)) => AnyValue::new_int(*i),
                    Some(Examples::Ints(ints)) => {
                        AnyValue::new_int(*ints.choose(&mut rng).unwrap_or(&42))
                    }
                    _ => AnyValue::new_int(42),
                },
                PrimitiveOrArrayTypeSpec::Double => match &attribute.examples {
                    Some(Examples::Double(d)) => AnyValue::new_double(f64::from(*d)),
                    Some(Examples::Doubles(doubles)) => AnyValue::new_double(f64::from(
                        *doubles.choose(&mut rng).unwrap_or(&(3.13).into()),
                    )),
                    _ => AnyValue::new_double(3.13),
                },
                PrimitiveOrArrayTypeSpec::String => match &attribute.examples {
                    Some(Examples::String(s)) => AnyValue::new_string(s.to_string()),
                    Some(Examples::Strings(strings)) => AnyValue::new_string(
                        strings
                            .choose(&mut rng)
                            .unwrap_or(&"value".to_owned())
                            .clone()
                            .to_string(),
                    ),
                    _ => AnyValue::new_string("value".to_string()),
                },
                PrimitiveOrArrayTypeSpec::Any => match &attribute.examples {
                    // Boolean-based examples
                    Some(Examples::Bool(b)) => AnyValue::new_bool(*b),
                    Some(Examples::Bools(booleans)) => {
                        AnyValue::new_bool(*booleans.choose(&mut rng).unwrap_or(&true))
                    }
                    Some(Examples::ListOfBools(list_of_bools)) => AnyValue::new_array(
                        list_of_bools
                            .choose(&mut rng)
                            .unwrap_or(&vec![true, false])
                            .iter()
                            .map(|b| AnyValue::new_bool(*b))
                            .collect::<Vec<_>>(),
                    ),

                    // Integer-based examples
                    Some(Examples::Int(i)) => AnyValue::new_int(*i),
                    Some(Examples::Ints(ints)) => {
                        AnyValue::new_int(*ints.choose(&mut rng).unwrap_or(&42))
                    }
                    Some(Examples::ListOfInts(list_of_ints)) => AnyValue::new_array(
                        list_of_ints
                            .choose(&mut rng)
                            .unwrap_or(&vec![42, 43])
                            .iter()
                            .map(|i| AnyValue::new_int(*i))
                            .collect::<Vec<_>>(),
                    ),
                    // Double-based examples
                    Some(Examples::Double(d)) => AnyValue::new_double(f64::from(*d)),
                    Some(Examples::Doubles(doubles)) => AnyValue::new_double(f64::from(
                        *doubles.choose(&mut rng).unwrap_or(&(3.13).into()),
                    )),
                    Some(Examples::ListOfDoubles(list_of_doubles)) => AnyValue::new_array(
                        list_of_doubles
                            .choose(&mut rng)
                            .unwrap_or(&vec![(3.13).into(), (3.15).into()])
                            .iter()
                            .map(|d| AnyValue::new_double(f64::from(*d)))
                            .collect::<Vec<_>>(),
                    ),
                    // String-based examples
                    Some(Examples::String(s)) => AnyValue::new_string(s.clone()),
                    Some(Examples::Strings(strings)) => AnyValue::new_string(
                        strings
                            .choose(&mut rng)
                            .unwrap_or(&"value".to_owned())
                            .clone()
                            .to_string(),
                    ),
                    Some(Examples::ListOfStrings(list_of_strings)) => AnyValue::new_array(
                        list_of_strings
                            .choose(&mut rng)
                            .unwrap_or(&vec!["value1".to_string(), "value2".to_string()])
                            .iter()
                            .map(AnyValue::new_string)
                            .collect::<Vec<_>>(),
                    ),
                    Some(Examples::Any(any)) => match any {
                        ValueSpec::Int(v) => AnyValue::new_int(*v),
                        ValueSpec::Double(v) => AnyValue::new_double(f64::from(*v)),
                        ValueSpec::String(v) => AnyValue::new_string(v.clone()),
                        ValueSpec::Bool(v) => AnyValue::new_bool(*v),
                    },
                    Some(Examples::Anys(anys)) => anys
                        .choose(&mut rng)
                        .map(|v| match v {
                            ValueSpec::Int(v) => AnyValue::new_int(*v),
                            ValueSpec::Double(v) => AnyValue::new_double(f64::from(*v)),
                            ValueSpec::String(v) => AnyValue::new_string(v.clone()),
                            ValueSpec::Bool(v) => AnyValue::new_bool(*v),
                        })
                        .unwrap_or(AnyValue::new_string("value".to_string())),
                    // Fallback to a default value
                    _ => AnyValue::new_string("value".to_string()),
                },
                PrimitiveOrArrayTypeSpec::Booleans => {
                    AnyValue::new_array(vec![AnyValue::new_bool(true), AnyValue::new_bool(false)])
                }
                PrimitiveOrArrayTypeSpec::Ints => match &attribute.examples {
                    Some(Examples::Ints(ints)) => AnyValue::new_array(
                        ints.iter()
                            .map(|i64| AnyValue::new_int(*i64))
                            .collect::<Vec<_>>(),
                    ),
                    Some(Examples::ListOfInts(list_of_ints)) => AnyValue::new_array(
                        list_of_ints
                            .choose(&mut rng)
                            .unwrap_or(&vec![42, 43])
                            .iter()
                            .map(|i| AnyValue::new_int(*i))
                            .collect::<Vec<_>>(),
                    ),
                    _ => AnyValue::new_array(vec![AnyValue::new_int(42), AnyValue::new_int(43)]),
                },
                PrimitiveOrArrayTypeSpec::Doubles => match &attribute.examples {
                    Some(Examples::Doubles(doubles)) => AnyValue::new_array(
                        doubles
                            .iter()
                            .map(|d| AnyValue::new_double(f64::from(*d)))
                            .collect::<Vec<_>>(),
                    ),
                    Some(Examples::ListOfDoubles(list_of_doubles)) => AnyValue::new_array(
                        list_of_doubles
                            .choose(&mut rng)
                            .unwrap_or(&vec![(3.13).into(), (3.15).into()])
                            .iter()
                            .map(|d| AnyValue::new_double(f64::from(*d)))
                            .collect::<Vec<_>>(),
                    ),
                    _ => AnyValue::new_array(vec![
                        AnyValue::new_double(3.13),
                        AnyValue::new_double(3.15),
                    ]),
                },
                PrimitiveOrArrayTypeSpec::Strings => match &attribute.examples {
                    Some(Examples::Strings(strings)) => AnyValue::new_array(
                        strings.iter().map(AnyValue::new_string).collect::<Vec<_>>(),
                    ),
                    Some(Examples::ListOfStrings(list_of_strings)) => AnyValue::new_array(
                        list_of_strings
                            .choose(&mut rng)
                            .unwrap_or(&vec!["value1".to_string(), "value2".to_string()])
                            .iter()
                            .map(AnyValue::new_string)
                            .collect::<Vec<_>>(),
                    ),
                    _ => AnyValue::new_array(vec![
                        AnyValue::new_string("value1".to_string()),
                        AnyValue::new_string("value2".to_string()),
                    ]),
                },
            };
            KeyValue::new(name, value)
        }
        AttributeType::Enum { members, .. } => {
            let value = match &members[0].value {
                ValueSpec::String(s) => AnyValue::new_string(s.clone()),
                ValueSpec::Int(i) => AnyValue::new_int(*i),
                ValueSpec::Double(d) => AnyValue::new_double(f64::from(*d)),
                ValueSpec::Bool(b) => AnyValue::new_bool(*b),
            };
            KeyValue::new(name, value)
        }
        AttributeType::Template(template_type_spec) => {
            // TODO Support examples when https://github.com/open-telemetry/semantic-conventions/issues/1740 is complete
            let value = match template_type_spec {
                TemplateTypeSpec::String => AnyValue::new_string("template_value".to_string()),
                TemplateTypeSpec::Int => AnyValue::new_int(42),
                TemplateTypeSpec::Double => AnyValue::new_double(3.13),
                TemplateTypeSpec::Boolean => AnyValue::new_bool(true),
                TemplateTypeSpec::Any => AnyValue::new_string("template_any_value".to_string()),
                TemplateTypeSpec::Strings => AnyValue::new_array(vec![
                    AnyValue::new_string("template_value1".to_string()),
                    AnyValue::new_string("template_value2".to_string()),
                ]),
                TemplateTypeSpec::Ints => {
                    AnyValue::new_array(vec![AnyValue::new_int(42), AnyValue::new_int(43)])
                }
                TemplateTypeSpec::Doubles => AnyValue::new_array(vec![
                    AnyValue::new_double(3.13),
                    AnyValue::new_double(3.15),
                ]),
                TemplateTypeSpec::Booleans => {
                    AnyValue::new_array(vec![AnyValue::new_bool(true), AnyValue::new_bool(false)])
                }
            };
            KeyValue::new(name, value)
        }
    }
}
