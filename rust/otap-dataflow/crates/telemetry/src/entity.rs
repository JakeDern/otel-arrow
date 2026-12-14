// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The entity registry.
//!
//! The registry holds two kinds of entities:
//!
//! - Typed entities (RFC 0012), registered with [`EntityRegistry::register_typed`].
//!   Each has an entity type, a registry-assigned [`Uid`], immutable attributes
//!   tagged `scope` or `metadata`, and typed relationships to other entities.
//!   Every registration creates a distinct entity; typed entities are never
//!   deduplicated or looked up by attribute values. The scope attributes (from
//!   the `part_of` chain, plus the targets of `runs_on` and `member_of` along
//!   that chain) are computed once at registration, since relationships that
//!   project onto signals never change.
//! - Attribute-set entities, registered with [`EntityRegistry::register`]. These
//!   are identified and deduplicated by their attribute values. They remain for
//!   tests and ad hoc scopes that are not part of the DFE entity model.

use crate::attributes::{AttributeSetHandler, AttributeValue};
use crate::descriptor::{AttributeField, AttributeValueType, AttributesDescriptor};
use crate::registry::EntityKey;
use parking_lot::Mutex;
use slotmap::SlotMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Debug, Display};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};

/// Environment variable that, when set to `1` or `true`, projects `metadata`
/// attributes onto scopes in addition to `scope` attributes. Placement of
/// metadata on signals is an open question in RFC 0012; the switch exists so
/// both placements can be measured.
pub const PROJECT_METADATA_ENV: &str = "OTAP_DFE_ENTITY_METADATA_ON_SCOPE";

/// Environment variable that, when set to `nearest`, keeps only the uid of the
/// nearest ephemeral entity of the containment chain on a scope (default
/// `all`: the uid of every ephemeral entity in the chain). Uids are globally
/// unique, so the nearest one identifies the whole chain. Experiment switch
/// for RFC 0012.
pub const UID_SCOPE_ENV: &str = "OTAP_DFE_ENTITY_UID_SCOPE";

/// A registry-assigned unique entity identifier (UUID v7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uid(uuid::Uuid);

impl Uid {
    /// Generates a new UUID v7 based identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

impl Default for Uid {
    fn default() -> Self {
        Self::new()
    }
}

impl Display for Uid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

/// Lifetime of an entity type relative to its containing entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    /// Cannot be recreated under the same name while its container exists.
    Stable,
    /// Can be recreated under the same name, or has no name. Its uid is placed
    /// on the scope.
    Ephemeral,
}

/// Relationship types between entities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelationshipKind {
    /// The source is contained by the target. Projected onto scope attributes.
    PartOf,
    /// The source is placed on the target resource. Projected onto scope attributes.
    RunsOn,
    /// The source is a member of the target group. Projected onto scope attributes.
    MemberOf,
    /// Data flows from the source to the target. Never projected.
    ConnectedTo,
}

impl RelationshipKind {
    /// Returns the relationship type name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PartOf => "part_of",
            Self::RunsOn => "runs_on",
            Self::MemberOf => "member_of",
            Self::ConnectedTo => "connected_to",
        }
    }

    /// Whether the relationship projects the target's scope attributes onto
    /// the scope of the source (other than through containment).
    #[must_use]
    pub const fn projects_target_onto_scope(self) -> bool {
        matches!(self, Self::RunsOn | Self::MemberOf)
    }
}

/// How an entity attribute maps onto OpenTelemetry signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributeTag {
    /// Placed on the scope of the entity and of every entity it contains.
    Scope,
    /// Descriptive; tracked on the entity but not projected onto signals by default.
    Metadata,
}

/// A declared entity attribute.
#[derive(Debug)]
pub struct EntityAttributeField {
    /// Attribute key, without the entity type prefix.
    pub key: &'static str,
    /// Signal mapping tag.
    pub tag: AttributeTag,
    /// Attribute value type.
    pub r#type: AttributeValueType,
    /// Short description.
    pub brief: &'static str,
}

/// Static description of an entity type.
#[derive(Debug)]
pub struct EntityDescriptor {
    /// Entity type, e.g. `node` or `pipeline_instance`.
    pub entity_type: &'static str,
    /// Lifetime relative to the containing entity.
    pub lifetime: Lifetime,
    /// Whether the entity is carried on the signal resource rather than the
    /// scope (the engine). Such entities contribute nothing to scopes.
    pub on_resource: bool,
    /// Declared attributes, in declaration order.
    pub attributes: &'static [EntityAttributeField],
}

/// A typed DFE entity. Implemented by `#[entity]` structs.
pub trait Entity {
    /// Static description of the entity type.
    fn descriptor(&self) -> &'static EntityDescriptor;
    /// Attribute values, in descriptor order.
    fn attribute_values(&self) -> Vec<AttributeValue>;
    /// Relationships to other registered entities.
    fn relationships(&self) -> Vec<(RelationshipKind, EntityKey)>;
}

/// The projected scope attributes of an entity (or the attribute set of an
/// attribute-set entity).
#[derive(Debug, Clone)]
pub struct EntityAttributeSet {
    descriptor: &'static AttributesDescriptor,
    /// Entity type for typed entities; used as the instrumentation scope name.
    entity_type: Option<&'static str>,
    /// Uid of the typed entity.
    uid: Option<Uid>,
    values: Arc<[AttributeValue]>,
    // Precomputed sorted indices of attributes by key for efficient equality and hashing.
    sorted_indices: Arc<[usize]>,
}

/// A registry of entities.
pub struct EntityRegistry {
    entities: SlotMap<EntityKey, EntityEntry>,
    entities_by_signature: HashMap<EntityAttributeSet, EntityKey>,
    project_metadata: bool,
    nearest_uid_only: bool,
}

impl Default for EntityRegistry {
    fn default() -> Self {
        let project_metadata = std::env::var(PROJECT_METADATA_ENV)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let nearest_uid_only = std::env::var(UID_SCOPE_ENV)
            .map(|v| v.eq_ignore_ascii_case("nearest"))
            .unwrap_or(false);
        Self {
            entities: SlotMap::with_key(),
            entities_by_signature: HashMap::new(),
            project_metadata,
            nearest_uid_only,
        }
    }
}

#[derive(Clone)]
struct TypedEntity {
    descriptor: &'static EntityDescriptor,
    values: Vec<AttributeValue>,
    extra: Option<BTreeMap<String, AttributeValue>>,
    relationships: Vec<Relationship>,
}

#[derive(Clone, Copy)]
struct Relationship {
    kind: RelationshipKind,
    target: EntityKey,
    target_uid: Uid,
}

#[derive(Clone)]
struct EntityEntry {
    uid: Uid,
    /// Projected scope attributes (typed) or the attribute set (attribute-set entity).
    attrs: Arc<EntityAttributeSet>,
    typed: Option<TypedEntity>,
    /// Reference count: the owner, every metric set, and every contained entity
    /// hold a reference. The entity is removed when it reaches zero.
    refs: usize,
}

/// A read-only view of an entity, used to list entities.
#[derive(Debug)]
pub struct EntityView<'a> {
    /// Registry-assigned uid.
    pub uid: Uid,
    /// Entity type (or attribute-set name for attribute-set entities).
    pub entity_type: &'static str,
    /// Unprefixed attributes (scope and metadata), plus `custom` if present.
    pub attributes: Vec<(&'static str, &'a AttributeValue)>,
    /// Relationships to other entities.
    pub relationships: Vec<(RelationshipKind, Uid)>,
}

impl AttributeSetHandler for EntityAttributeSet {
    fn descriptor(&self) -> &'static AttributesDescriptor {
        self.descriptor
    }

    fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
        std::borrow::Cow::Borrowed(&self.values)
    }

    fn entity_type(&self) -> Option<&'static str> {
        self.entity_type
    }

    fn entity_uid(&self) -> Option<Uid> {
        self.uid
    }
}

impl EntityAttributeSet {
    fn new(attrs: impl AttributeSetHandler) -> Self {
        let descriptor = attrs.descriptor();
        let values: Arc<[AttributeValue]> = attrs.attribute_values().into();
        Self::from_parts(descriptor, None, None, values)
    }

    fn from_parts(
        descriptor: &'static AttributesDescriptor,
        entity_type: Option<&'static str>,
        uid: Option<Uid>,
        values: Arc<[AttributeValue]>,
    ) -> Self {
        assert_eq!(
            descriptor.fields.len(),
            values.len(),
            "descriptor.fields and attribute values length must match"
        );

        let mut indices: Vec<usize> = (0..descriptor.fields.len()).collect();
        indices.sort_by(|&left, &right| {
            descriptor.fields[left]
                .key
                .cmp(descriptor.fields[right].key)
        });

        Self {
            descriptor,
            entity_type,
            uid,
            values,
            sorted_indices: indices.into(),
        }
    }
}

impl PartialEq for EntityAttributeSet {
    fn eq(&self, other: &Self) -> bool {
        // Defensive: in release builds, return false on length mismatch to avoid OOB access.
        if self.descriptor.fields.len() != self.values.len()
            || other.descriptor.fields.len() != other.values.len()
        {
            return false;
        }

        if self.sorted_indices.len() != other.sorted_indices.len() {
            return false;
        }

        self.sorted_indices
            .iter()
            .zip(other.sorted_indices.iter())
            .all(|(lhs_idx, rhs_idx)| {
                let lhs_field = &self.descriptor.fields[*lhs_idx];
                let rhs_field = &other.descriptor.fields[*rhs_idx];
                if lhs_field.key != rhs_field.key || lhs_field.r#type != rhs_field.r#type {
                    return false;
                }
                let lhs_value = &self.values[*lhs_idx];
                let rhs_value = &other.values[*rhs_idx];
                attribute_value_equal(lhs_value, rhs_value)
            })
    }
}

impl Eq for EntityAttributeSet {}

impl Hash for EntityAttributeSet {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let descriptor_len = self.descriptor.fields.len();
        let values_len = self.values.len();
        descriptor_len.hash(state);
        values_len.hash(state);
        if descriptor_len != values_len {
            return;
        }

        self.sorted_indices.len().hash(state);
        for idx in self.sorted_indices.iter() {
            let field = &self.descriptor.fields[*idx];
            field.key.hash(state);
            attribute_value_type_rank(field.r#type).hash(state);
            let value = &self.values[*idx];
            hash_attribute_value(value, state);
        }
    }
}

impl Debug for EntityRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntityRegistry")
            .field("entities_len", &self.entities.len())
            .finish()
    }
}

/// Register returns an entity key and information about whether the key was
/// created or already existing.
pub enum RegisterOutcome {
    /// The entity was first registered.
    Created(EntityKey),
    /// The entity was previously registered.
    Existing(EntityKey),
}

impl RegisterOutcome {
    /// Returns the entity key, consumes the outcome.
    #[must_use]
    pub const fn key(self) -> EntityKey {
        match self {
            Self::Created(k) => k,
            Self::Existing(k) => k,
        }
    }
}

impl EntityRegistry {
    /// Registers (or reuses) an attribute-set entity and returns its key.
    #[must_use]
    pub(crate) fn register(&mut self, attrs: impl AttributeSetHandler) -> RegisterOutcome {
        let entity = EntityAttributeSet::new(attrs);
        if let Some(existing) = self.entities_by_signature.get(&entity) {
            if let Some(entry) = self.entities.get_mut(*existing) {
                entry.refs = entry.refs.saturating_add(1);
            }
            return RegisterOutcome::Existing(*existing);
        }

        let attrs = Arc::new(entity.clone());

        let entity_key = self.entities.insert(EntityEntry {
            uid: Uid::new(),
            attrs,
            typed: None,
            refs: 1,
        });
        let _ = self.entities_by_signature.insert(entity, entity_key);
        RegisterOutcome::Created(entity_key)
    }

    /// Registers a typed entity and returns its key.
    ///
    /// Every call creates a distinct entity. `uid` overrides the generated uid
    /// (used for the engine, whose uid is fixed before the resource is built).
    /// `extra` carries user-configured attributes, kept as a single `custom`
    /// map scope attribute.
    ///
    /// Preconditions: relationship targets are registered; at most one
    /// `part_of` relationship.
    pub(crate) fn register_typed(
        &mut self,
        entity: &dyn Entity,
        extra: Option<BTreeMap<String, AttributeValue>>,
        uid: Option<Uid>,
    ) -> EntityKey {
        let descriptor = entity.descriptor();
        let values = entity.attribute_values();
        assert_eq!(
            descriptor.attributes.len(),
            values.len(),
            "entity descriptor attributes and values length must match"
        );
        let uid = uid.unwrap_or_default();
        let mut relationships = Vec::new();
        for (kind, target) in entity.relationships() {
            let target_uid = self
                .entities
                .get(target)
                .map(|e| e.uid)
                .expect("relationship target must be registered");
            relationships.push(Relationship {
                kind,
                target,
                target_uid,
            });
        }
        debug_assert!(
            relationships
                .iter()
                .filter(|r| r.kind == RelationshipKind::PartOf)
                .count()
                <= 1,
            "an entity is part_of at most one container"
        );

        let parent = relationships
            .iter()
            .find(|r| r.kind == RelationshipKind::PartOf)
            .map(|r| r.target);

        let mut own_scope = Vec::new();
        if !descriptor.on_resource {
            if descriptor.lifetime == Lifetime::Ephemeral {
                own_scope.push((
                    intern_key(descriptor.entity_type, "uid"),
                    AttributeValue::String(uid.to_string()),
                ));
            }
            for (field, value) in descriptor.attributes.iter().zip(values.iter()) {
                let projected = match field.tag {
                    AttributeTag::Scope => true,
                    AttributeTag::Metadata => self.project_metadata,
                };
                if projected {
                    own_scope.push((intern_key(descriptor.entity_type, field.key), value.clone()));
                }
            }
        }

        let (mut scope_keys, mut scope_values) = match parent.and_then(|p| self.entities.get(p)) {
            Some(parent) => (
                parent
                    .attrs
                    .descriptor
                    .fields
                    .iter()
                    .map(|f| f.key)
                    .collect::<Vec<_>>(),
                parent.attrs.values.to_vec(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        // The parent's own custom attributes are not inherited.
        if let Some(pos) = scope_keys.iter().position(|k| *k == "custom") {
            let _ = scope_keys.remove(pos);
            let _ = scope_values.remove(pos);
        }
        // With nearest-uid scopes, an ephemeral entity's own uid replaces the
        // uids inherited from its chain. The inherited scope only holds uids of
        // ephemeral containers (runs_on targets are stable).
        if self.nearest_uid_only
            && descriptor.lifetime == Lifetime::Ephemeral
            && !descriptor.on_resource
        {
            let mut i = 0;
            while i < scope_keys.len() {
                if scope_keys[i].ends_with(".uid") {
                    let _ = scope_keys.remove(i);
                    let _ = scope_values.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        for (key, value) in &own_scope {
            scope_keys.push(key);
            scope_values.push(value.clone());
        }
        // Targets of runs_on/member_of apply to every signal of the entity, so
        // the target's projected scope (its own containment chain, e.g.
        // numa_node.id then core.id) follows the entity's own contribution, and
        // is inherited by contained entities through the parent's scope. The
        // target's custom attributes are not projected.
        for rel in &relationships {
            if !rel.kind.projects_target_onto_scope() {
                continue;
            }
            let Some(target) = self.entities.get(rel.target) else {
                continue;
            };
            let fields = target.attrs.descriptor.fields.iter();
            for (field, value) in fields.zip(target.attrs.values.iter()) {
                if field.key == "custom" {
                    continue;
                }
                debug_assert!(
                    !scope_keys.contains(&field.key),
                    "projected scope attribute `{}` is provided more than once",
                    field.key
                );
                scope_keys.push(field.key);
                scope_values.push(value.clone());
            }
        }
        if let Some(extra) = extra.as_ref().filter(|m| !m.is_empty()) {
            scope_keys.push("custom");
            scope_values.push(AttributeValue::Map(extra.clone()));
        }

        let attrs_descriptor =
            intern_descriptor(descriptor.entity_type, &scope_keys, &scope_values);
        let attrs = Arc::new(EntityAttributeSet::from_parts(
            attrs_descriptor,
            Some(descriptor.entity_type),
            Some(uid),
            scope_values.into(),
        ));

        // Contained entities, and entities placed on a target, keep the target alive.
        for rel in &relationships {
            if rel.kind != RelationshipKind::ConnectedTo
                && let Some(target) = self.entities.get_mut(rel.target)
            {
                target.refs = target.refs.saturating_add(1);
            }
        }

        self.entities.insert(EntityEntry {
            uid,
            attrs,
            typed: Some(TypedEntity {
                descriptor,
                values,
                extra,
                relationships,
            }),
            refs: 1,
        })
    }

    /// Adds a `connected_to` relationship to an existing typed entity.
    ///
    /// `connected_to` is never projected onto signals, so it can be added after
    /// registration without invalidating cached projections. This is needed
    /// because the engine wires channels after the nodes and ports exist.
    pub(crate) fn add_connected_to(&mut self, source: EntityKey, target: EntityKey) -> bool {
        let Some(target_uid) = self.entities.get(target).map(|e| e.uid) else {
            return false;
        };
        let Some(typed) = self.entities.get_mut(source).and_then(|e| e.typed.as_mut()) else {
            return false;
        };
        typed.relationships.push(Relationship {
            kind: RelationshipKind::ConnectedTo,
            target,
            target_uid,
        });
        true
    }

    /// Increments the reference count for an existing entity key.
    #[must_use]
    pub fn retain(&mut self, entity_key: EntityKey) -> bool {
        if let Some(entry) = self.entities.get_mut(entity_key) {
            entry.refs = entry.refs.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// Releases one reference on an entity. Returns true if the key was found.
    ///
    /// When the count reaches zero the entity is removed, releasing the
    /// references it holds on its `part_of`, `runs_on`, and `member_of` targets.
    #[must_use]
    pub fn unregister(&mut self, entity_key: EntityKey) -> bool {
        let Some(entry) = self.entities.get_mut(entity_key) else {
            return false;
        };

        if entry.refs > 1 {
            entry.refs -= 1;
            return true;
        }

        let entry = self.entities.remove(entity_key).expect("entry exists");
        match entry.typed {
            None => {
                let _ = self.entities_by_signature.remove(entry.attrs.as_ref());
            }
            Some(typed) => {
                for rel in typed.relationships {
                    if rel.kind != RelationshipKind::ConnectedTo {
                        let _ = self.unregister(rel.target);
                    }
                }
            }
        }
        true
    }

    /// Returns the total number of registered entities.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entities.len()
    }

    /// Returns true if there are no registered entities.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a reference to the projected scope attributes for the given key.
    #[must_use]
    pub fn get(&self, key: EntityKey) -> Option<&EntityAttributeSet> {
        self.entities.get(key).map(|entry| entry.attrs.as_ref())
    }

    /// Returns a shared handle on the projected scope attributes for the given key.
    #[must_use]
    pub fn get_shared(&self, key: EntityKey) -> Option<Arc<EntityAttributeSet>> {
        self.entities.get(key).map(|entry| entry.attrs.clone())
    }

    /// Returns the uid of an entity.
    #[must_use]
    pub fn uid(&self, key: EntityKey) -> Option<Uid> {
        self.entities.get(key).map(|entry| entry.uid)
    }

    /// Visits all registered entities' scope attributes.
    pub fn visit_entities<F>(&self, mut f: F)
    where
        F: FnMut(EntityKey, &dyn AttributeSetHandler),
    {
        for (key, attrs) in self.entities.iter() {
            f(key, attrs.attrs.as_ref());
        }
    }

    /// Visits every entity as an [`EntityView`], in registration order.
    pub fn visit_entity_views<F>(&self, mut f: F)
    where
        F: FnMut(EntityView<'_>),
    {
        let mut entries: Vec<&EntityEntry> = self.entities.values().collect();
        entries.sort_by_key(|e| e.uid);
        for entry in entries {
            let view = match &entry.typed {
                Some(typed) => {
                    let mut attributes: Vec<(&'static str, &AttributeValue)> = typed
                        .descriptor
                        .attributes
                        .iter()
                        .map(|f| f.key)
                        .zip(typed.values.iter())
                        .collect();
                    if let Some(extra) = &typed.extra
                        && !extra.is_empty()
                    {
                        // The `custom` map is the last scope value when present.
                        if let Some(value) = entry.attrs.values.last() {
                            attributes.push(("custom", value));
                        }
                    }
                    EntityView {
                        uid: entry.uid,
                        entity_type: typed.descriptor.entity_type,
                        attributes,
                        relationships: typed
                            .relationships
                            .iter()
                            .map(|r| (r.kind, r.target_uid))
                            .collect(),
                    }
                }
                None => EntityView {
                    uid: entry.uid,
                    entity_type: entry.attrs.descriptor.name,
                    attributes: entry
                        .attrs
                        .descriptor
                        .fields
                        .iter()
                        .map(|f| f.key)
                        .zip(entry.attrs.values.iter())
                        .collect(),
                    relationships: Vec::new(),
                },
            };
            f(view);
        }
    }
}

/// Interns `<entity_type>.<key>` as a `'static` string.
fn intern_key(entity_type: &str, key: &str) -> &'static str {
    static KEYS: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Default::default);
    let joined = format!("{entity_type}.{key}");
    let mut keys = KEYS.lock();
    if let Some(existing) = keys.get(joined.as_str()) {
        return existing;
    }
    let leaked: &'static str = Box::leak(joined.into_boxed_str());
    let _ = keys.insert(leaked);
    leaked
}

/// Interns a scope attributes descriptor for a given entity type and key list.
///
/// The set of distinct key lists is bounded by the entity types (times
/// with/without custom attributes), so leaking one descriptor per list is fine.
fn intern_descriptor(
    entity_type: &'static str,
    keys: &[&'static str],
    values: &[AttributeValue],
) -> &'static AttributesDescriptor {
    type DescriptorKey = (&'static str, Vec<(&'static str, u8)>);
    static DESCRIPTORS: LazyLock<Mutex<HashMap<DescriptorKey, &'static AttributesDescriptor>>> =
        LazyLock::new(Default::default);
    let fields: Vec<(&'static str, AttributeValueType)> = keys
        .iter()
        .zip(values.iter())
        .map(|(k, v)| (*k, value_type(v)))
        .collect();
    let lookup: DescriptorKey = (
        entity_type,
        fields
            .iter()
            .map(|(k, t)| (*k, attribute_value_type_rank(*t)))
            .collect(),
    );
    let mut descriptors = DESCRIPTORS.lock();
    if let Some(existing) = descriptors.get(&lookup) {
        return existing;
    }
    let fields: &'static [AttributeField] = Box::leak(
        fields
            .into_iter()
            .map(|(key, r#type)| AttributeField {
                key,
                r#type,
                brief: "",
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let descriptor: &'static AttributesDescriptor = Box::leak(Box::new(AttributesDescriptor {
        name: entity_type,
        fields,
    }));
    let _ = descriptors.insert(lookup, descriptor);
    descriptor
}

const fn value_type(value: &AttributeValue) -> AttributeValueType {
    match value {
        AttributeValue::String(_) => AttributeValueType::String,
        AttributeValue::Int(_) | AttributeValue::UInt(_) => AttributeValueType::Int,
        AttributeValue::Double(_) => AttributeValueType::Double,
        AttributeValue::Boolean(_) => AttributeValueType::Boolean,
        AttributeValue::Map(_) => AttributeValueType::Map,
    }
}

fn hash_attribute_value<H: Hasher>(value: &AttributeValue, state: &mut H) {
    match value {
        AttributeValue::String(v) => {
            0u8.hash(state);
            v.hash(state);
        }
        AttributeValue::Int(v) => {
            1u8.hash(state);
            v.hash(state);
        }
        AttributeValue::UInt(v) => {
            2u8.hash(state);
            v.hash(state);
        }
        AttributeValue::Double(v) => {
            3u8.hash(state);
            v.to_bits().hash(state);
        }
        AttributeValue::Boolean(v) => {
            4u8.hash(state);
            v.hash(state);
        }
        AttributeValue::Map(m) => {
            5u8.hash(state);
            m.len().hash(state);
            // BTreeMap iterates in sorted key order, so hashing is deterministic.
            for (k, v) in m {
                k.hash(state);
                hash_attribute_value(v, state);
            }
        }
    }
}

const fn attribute_value_type_rank(value_type: AttributeValueType) -> u8 {
    match value_type {
        AttributeValueType::String => 0,
        AttributeValueType::Int => 1,
        AttributeValueType::Double => 2,
        AttributeValueType::Boolean => 3,
        AttributeValueType::Map => 4,
    }
}

fn attribute_value_equal(left: &AttributeValue, right: &AttributeValue) -> bool {
    match (left, right) {
        (AttributeValue::String(a), AttributeValue::String(b)) => a == b,
        (AttributeValue::Int(a), AttributeValue::Int(b)) => a == b,
        (AttributeValue::UInt(a), AttributeValue::UInt(b)) => a == b,
        (AttributeValue::Double(a), AttributeValue::Double(b)) => a.to_bits() == b.to_bits(),
        (AttributeValue::Boolean(a), AttributeValue::Boolean(b)) => a == b,
        (AttributeValue::Map(a), AttributeValue::Map(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod typed_tests {
    use super::*;
    use crate::registry::{EngineEntity, TelemetryRegistryHandle};
    use otel_arrow_dfe_telemetry_macros::entity;
    use std::borrow::Cow;

    #[entity(type = "numa_node", lifetime = "stable")]
    struct NumaNode {
        #[scope]
        id: u64,
    }

    #[entity(type = "core", lifetime = "stable")]
    struct Core {
        #[scope]
        id: u64,
        #[part_of]
        numa_node: EntityKey,
    }

    #[entity(type = "pipeline", lifetime = "ephemeral")]
    struct Pipeline {
        #[scope]
        id: Cow<'static, str>,
        #[part_of]
        engine: EntityKey,
    }

    #[entity(type = "pipeline_instance", lifetime = "ephemeral")]
    struct PipelineInstance {
        #[metadata]
        deployment_generation: u64,
        #[part_of]
        pipeline: EntityKey,
        #[runs_on]
        core: EntityKey,
    }

    #[entity(type = "node", lifetime = "stable")]
    struct Node {
        #[scope]
        id: Cow<'static, str>,
        #[metadata]
        urn: Cow<'static, str>,
        #[part_of]
        pipeline_instance: EntityKey,
        #[connected_to]
        peers: Vec<EntityKey>,
    }

    fn scope_map(registry: &EntityRegistry, key: EntityKey) -> Vec<(String, String)> {
        registry
            .get(key)
            .expect("registered")
            .iter_attributes()
            .map(|(k, v)| (k.to_owned(), v.to_string_value()))
            .collect()
    }

    fn chain(registry: &mut EntityRegistry) -> (EntityKey, EntityKey, EntityKey, EntityKey) {
        let engine = registry.register_typed(&EngineEntity {}, None, None);
        let numa_node = registry.register_typed(&NumaNode { id: 1 }, None, None);
        let core = registry.register_typed(&Core { id: 3, numa_node }, None, None);
        let pipeline = registry.register_typed(
            &Pipeline {
                id: "main".into(),
                engine,
            },
            None,
            None,
        );
        let instance = registry.register_typed(
            &PipelineInstance {
                deployment_generation: 2,
                pipeline,
                core,
            },
            None,
            None,
        );
        (engine, core, pipeline, instance)
    }

    /// Scenario: a node is registered under a pipeline instance that runs on a core.
    /// Guarantees: the scope is the part_of chain (uids of ephemeral entities,
    /// prefixed scope attributes, no metadata, nothing from the resource-level
    /// engine), with the scope of the instance's runs_on target (numa_node.id,
    /// core.id) placed right after the instance uid and inherited by the node.
    #[test]
    fn projects_part_of_chain_and_runs_on_onto_scope() {
        let mut registry = EntityRegistry::default();
        registry.project_metadata = false;
        registry.nearest_uid_only = false;
        let (_, _, pipeline, instance) = chain(&mut registry);
        let node = registry.register_typed(
            &Node {
                id: "batch".into(),
                urn: "urn:test".into(),
                pipeline_instance: instance,
                peers: Vec::new(),
            },
            None,
            None,
        );
        let scope = scope_map(&registry, node);
        let keys: Vec<&str> = scope.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "pipeline.uid",
                "pipeline.id",
                "pipeline_instance.uid",
                "numa_node.id",
                "core.id",
                "node.id"
            ]
        );
        assert_eq!(scope[0].1, registry.uid(pipeline).unwrap().to_string());
        assert_eq!(scope[3].1, "1");
        assert_eq!(scope[4].1, "3");
        assert_eq!(scope[5].1, "batch");
        assert_eq!(registry.get(node).unwrap().entity_type(), Some("node"));
    }

    /// Scenario: nearest-uid scopes are enabled and a node is registered under
    /// an ephemeral pipeline instance of an ephemeral pipeline.
    /// Guarantees: the node's scope carries only the instance uid (plus all
    /// names and placement), while the pipeline's own scope keeps its uid.
    #[test]
    fn nearest_uid_scope_keeps_only_the_nearest_ephemeral_uid() {
        let mut registry = EntityRegistry::default();
        registry.project_metadata = false;
        registry.nearest_uid_only = true;
        let (_, _, pipeline, instance) = chain(&mut registry);
        let node = registry.register_typed(
            &Node {
                id: "batch".into(),
                urn: "urn:test".into(),
                pipeline_instance: instance,
                peers: Vec::new(),
            },
            None,
            None,
        );
        let scope = scope_map(&registry, node);
        let keys: Vec<&str> = scope.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "pipeline.id",
                "pipeline_instance.uid",
                "numa_node.id",
                "core.id",
                "node.id"
            ]
        );
        assert_eq!(scope[1].1, registry.uid(instance).unwrap().to_string());

        let pipeline_scope = scope_map(&registry, pipeline);
        let keys: Vec<&str> = pipeline_scope.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["pipeline.uid", "pipeline.id"]);
    }

    /// Scenario: two identical entities are registered.
    /// Guarantees: they are distinct entities with distinct uids and scopes.
    #[test]
    fn typed_entities_are_never_deduplicated() {
        let mut registry = EntityRegistry::default();
        let a = registry.register_typed(&NumaNode { id: 1 }, None, None);
        let b = registry.register_typed(&NumaNode { id: 1 }, None, None);
        assert_ne!(a, b);
        assert_ne!(registry.uid(a), registry.uid(b));
        assert_eq!(registry.len(), 2);
    }

    /// Scenario: a container is unregistered by its owner while a contained entity lives.
    /// Guarantees: the container stays until the contained entity is removed.
    #[test]
    fn contained_entities_keep_their_container_alive() {
        let mut registry = EntityRegistry::default();
        let (engine, core, pipeline, instance) = chain(&mut registry);
        assert!(registry.unregister(pipeline));
        assert!(registry.unregister(core));
        assert!(registry.get(pipeline).is_some());
        assert!(registry.unregister(instance));
        assert!(registry.get(instance).is_none());
        assert!(registry.get(pipeline).is_none());
        assert!(registry.get(core).is_none());
        assert!(registry.get(engine).is_some());
    }

    /// Scenario: a connected_to relationship is added after registration and
    /// custom attributes are supplied.
    /// Guarantees: the view lists unprefixed attributes, custom, and relationships by uid.
    #[test]
    fn entity_views_list_attributes_and_relationships() {
        let mut registry = EntityRegistry::default();
        let (_, core, _, instance) = chain(&mut registry);
        let mut custom = BTreeMap::new();
        let _ = custom.insert("team".to_owned(), AttributeValue::String("obs".into()));
        let node = registry.register_typed(
            &Node {
                id: "recv".into(),
                urn: "urn:test".into(),
                pipeline_instance: instance,
                peers: Vec::new(),
            },
            Some(custom),
            None,
        );
        assert!(registry.add_connected_to(node, core));
        let scope = scope_map(&registry, node);
        assert_eq!(scope.last().unwrap().0, "custom");

        let mut found = false;
        registry.visit_entity_views(|view| {
            if view.entity_type != "node" {
                return;
            }
            found = true;
            let keys: Vec<&str> = view.attributes.iter().map(|(k, _)| *k).collect();
            assert_eq!(keys, ["id", "urn", "custom"]);
            let kinds: Vec<&str> = view.relationships.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(kinds, ["part_of", "connected_to"]);
            assert_eq!(view.relationships[1].1, registry.uid(core).unwrap());
        });
        assert!(found);
    }

    /// Scenario: the engine entity is requested twice from a registry handle.
    /// Guarantees: it is registered once with the uid fixed at registry creation.
    #[test]
    fn engine_entity_uses_fixed_uid() {
        let handle = TelemetryRegistryHandle::new();
        let a = handle.engine_entity();
        let b = handle.engine_entity();
        assert_eq!(a, b);
        assert_eq!(handle.entity_uid(a), Some(handle.engine_uid()));
        assert_eq!(handle.entity_type(a), Some("engine"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::{AttributeSetHandler, AttributeValue};
    use crate::descriptor::{AttributeField, AttributeValueType, AttributesDescriptor};

    static MOCK_ATTRIBUTES_DESCRIPTOR: AttributesDescriptor = AttributesDescriptor {
        name: "test_attributes",
        fields: &[AttributeField {
            key: "test_key",
            r#type: AttributeValueType::String,
            brief: "Test attribute",
        }],
    };

    #[derive(Debug)]
    struct MockAttributeSet {
        values: Vec<AttributeValue>,
    }

    impl MockAttributeSet {
        fn new(value: String) -> Self {
            Self {
                values: vec![AttributeValue::String(value)],
            }
        }
    }

    impl AttributeSetHandler for MockAttributeSet {
        fn descriptor(&self) -> &'static AttributesDescriptor {
            &MOCK_ATTRIBUTES_DESCRIPTOR
        }

        fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
            std::borrow::Cow::Borrowed(&self.values)
        }
    }

    /// Scenario: a handwritten attribute set provides no value for its descriptor field.
    /// Guarantees: registration rejects the mismatch immediately, including in release builds.
    #[test]
    #[should_panic(expected = "descriptor.fields and attribute values length must match")]
    fn register_rejects_missing_attribute_values() {
        let mut registry = EntityRegistry::default();
        let _ = registry.register(MockAttributeSet { values: vec![] });
    }

    /// Scenario: a handwritten attribute set provides more values than descriptor fields.
    /// Guarantees: registration rejects extra values without waiting for attribute iteration.
    #[test]
    #[should_panic(expected = "descriptor.fields and attribute values length must match")]
    fn register_rejects_extra_attribute_values() {
        let mut registry = EntityRegistry::default();
        let _ = registry.register(MockAttributeSet {
            values: vec![
                AttributeValue::String("first".into()),
                AttributeValue::String("extra".into()),
            ],
        });
    }

    #[test]
    fn test_register_dedupes() {
        let mut registry = EntityRegistry::default();

        let outcome1 = registry.register(MockAttributeSet::new("value".to_string()));
        let outcome2 = registry.register(MockAttributeSet::new("value".to_string()));
        assert!(matches!(outcome1, RegisterOutcome::Created(_)));
        assert!(matches!(outcome2, RegisterOutcome::Existing(_)));

        assert_eq!(outcome1.key(), outcome2.key());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn test_dedupes_sorted_attributes() {
        static DESCRIPTOR_A: AttributesDescriptor = AttributesDescriptor {
            name: "attrs_a",
            fields: &[
                AttributeField {
                    key: "alpha",
                    r#type: AttributeValueType::String,
                    brief: "alpha",
                },
                AttributeField {
                    key: "beta",
                    r#type: AttributeValueType::Int,
                    brief: "beta",
                },
            ],
        };

        static DESCRIPTOR_B: AttributesDescriptor = AttributesDescriptor {
            name: "attrs_b",
            fields: &[
                AttributeField {
                    key: "beta",
                    r#type: AttributeValueType::Int,
                    brief: "beta",
                },
                AttributeField {
                    key: "alpha",
                    r#type: AttributeValueType::String,
                    brief: "alpha",
                },
            ],
        };

        #[derive(Debug)]
        struct AttributeSetA {
            values: Vec<AttributeValue>,
        }

        #[derive(Debug)]
        struct AttributeSetB {
            values: Vec<AttributeValue>,
        }

        impl AttributeSetHandler for AttributeSetA {
            fn descriptor(&self) -> &'static AttributesDescriptor {
                &DESCRIPTOR_A
            }

            fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
                std::borrow::Cow::Borrowed(&self.values)
            }
        }

        impl AttributeSetHandler for AttributeSetB {
            fn descriptor(&self) -> &'static AttributesDescriptor {
                &DESCRIPTOR_B
            }

            fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
                std::borrow::Cow::Borrowed(&self.values)
            }
        }

        let mut registry = EntityRegistry::default();

        let outcome1 = registry.register(AttributeSetA {
            values: vec![
                AttributeValue::String("value".to_string()),
                AttributeValue::Int(7),
            ],
        });
        assert!(matches!(outcome1, RegisterOutcome::Created(_)));
        let outcome2 = registry.register(AttributeSetB {
            values: vec![
                AttributeValue::Int(7),
                AttributeValue::String("value".to_string()),
            ],
        });
        assert!(matches!(outcome2, RegisterOutcome::Existing(_)));

        assert_eq!(outcome1.key(), outcome2.key());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn test_get_attributes() {
        let mut registry = EntityRegistry::default();

        let key = registry
            .register(MockAttributeSet::new("value".to_string()))
            .key();
        let attrs = registry.get_shared(key).expect("missing attributes");

        let collected: Vec<_> = attrs.iter_attributes().collect();
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].0, "test_key");
        assert_eq!(*collected[0].1, AttributeValue::String("value".to_string()));
    }

    #[test]
    fn test_unregister() {
        let mut registry = EntityRegistry::default();

        let key = registry
            .register(MockAttributeSet::new("value".to_string()))
            .key();
        let _dup = registry
            .register(MockAttributeSet::new("value".to_string()))
            .key();

        assert!(registry.unregister(key));
        assert_eq!(registry.len(), 1);
        assert!(registry.get_shared(key).is_some());
        assert!(registry.unregister(key));
        assert_eq!(registry.len(), 0);
        assert!(registry.get_shared(key).is_none());
        assert!(!registry.unregister(key));
    }
}
