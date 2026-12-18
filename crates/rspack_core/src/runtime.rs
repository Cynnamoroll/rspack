use std::{
  cmp::Ordering,
  collections::hash_map,
  hash::Hash,
  sync::{Arc, PoisonError, RwLock},
};

use arc_swap::ArcSwap;
use once_cell::sync::OnceCell;
use rspack_cacheable::{
  ContextGuard, Error as CacheableError, Result as CacheableResult, cacheable,
  with::{Custom, CustomConverter},
};
use rspack_hash::{RspackHash, RspackHasher};
use rspack_util::sort::SortExt;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use smol_str::{SmolStr, SmolStrBuilder};

use crate::{EntryOptions, EntryRuntime, TinyBitSet};

/// A dense id for a runtime name, scoped to the [`RuntimeNames`] that handed
/// it out.
///
/// Ids never change for the lifetime of a compiler, so a [`TinyBitSet`] of ids
/// keeps its meaning across compilations, incremental rebuilds and in-memory
/// cache entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuntimeNameId(u32);

impl RuntimeNameId {
  #[inline]
  fn index(self) -> usize {
    self.0 as usize
  }

  #[inline]
  fn from_index(index: usize) -> Self {
    Self(index as u32)
  }
}

#[derive(Clone, Default)]
struct RuntimeNameTable {
  names_by_id: Vec<SmolStr>,
  ids_by_name: Vec<RuntimeNameId>,
}

impl RuntimeNameTable {
  fn len(&self) -> usize {
    self.names_by_id.len()
  }

  fn search_name(&self, name: &str) -> Result<usize, usize> {
    self
      .ids_by_name
      .binary_search_by_key(&name, |id| self.names_by_id[id.index()].as_str())
  }

  fn get(&self, name: &str) -> Option<RuntimeNameId> {
    self.search_name(name).ok().map(|i| self.ids_by_name[i])
  }

  fn name(&self, id: RuntimeNameId) -> SmolStr {
    self
      .names_by_id
      .get(id.index())
      .cloned()
      .unwrap_or_default()
  }

  fn insert(&mut self, name: &str) -> RuntimeNameId {
    match self.search_name(name) {
      Ok(i) => self.ids_by_name[i],
      Err(i) => {
        let id = RuntimeNameId::from_index(self.len());
        self.names_by_id.push(SmolStr::new(name));
        self.ids_by_name.insert(i, id);
        id
      }
    }
  }

  /// The ids set in `bits`, ordered by name.
  fn sorted_ids(&self, bits: &TinyBitSet) -> SmallVec<[RuntimeNameId; 4]> {
    let len = bits.len();
    if len <= 1 {
      let mut ids = SmallVec::new();
      if let Some(index) = bits.iter().next()
        && index < self.len()
      {
        ids.push(RuntimeNameId::from_index(index));
      }
      return ids;
    }

    let mut ids: SmallVec<[RuntimeNameId; 4]> = SmallVec::with_capacity(len.min(self.len()));
    // For dense sets the name index is already sorted and costs at most two
    // membership checks per selected name.
    if len > self.len() / 2 {
      ids.extend(
        self
          .ids_by_name
          .iter()
          .copied()
          .filter(|id| bits.contains(id.index())),
      );
      return ids;
    }

    let members = bits.iter().take_while(|&index| index < self.len());
    if len <= ids.inline_size() {
      ids.extend(members.map(RuntimeNameId::from_index));
      ids.sort_insertion_by_key(|id| self.names_by_id[id.index()].as_str());
    } else {
      // Resolve each name once before comparing the larger sparse sets.
      let mut keyed = Vec::with_capacity(len);
      keyed.extend(members.map(|index| {
        (
          self.names_by_id[index].as_str(),
          RuntimeNameId::from_index(index),
        )
      }));
      keyed.sort_introsort_by_key(|&(name, _)| name);
      ids.extend(keyed.into_iter().map(|(_, id)| id));
    }
    ids
  }

  fn keys_for_bits(&self, bits: &TinyBitSet) -> RuntimeSpecKeys {
    let ids = self.sorted_ids(bits);
    RuntimeNames::keys_from_names(ids.iter().map(|id| self.names_by_id[id.index()].as_str()))
  }

  fn for_each_sorted_name(&self, f: &mut impl FnMut(RuntimeNameId, &str)) {
    for &id in &self.ids_by_name {
      f(id, &self.names_by_id[id.index()]);
    }
  }
}

/// The collection-phase interner of runtime names.
///
/// Names are stored in insertion order so their ids remain stable. A sorted
/// index supports lookup by name without storing a second copy of each name.
/// [`RuntimeNameInterner::freeze`] turns the interner into the immutable
/// [`FrozenRuntimeNameInterner`] snapshot the consumption phase reads from, so
/// the concurrent interner only exists while a build is collecting names.
pub struct RuntimeNameInterner {
  table: RwLock<RuntimeNameTable>,
}

impl Default for RuntimeNameInterner {
  fn default() -> Self {
    Self {
      table: RwLock::new(RuntimeNameTable::default()),
    }
  }
}

impl RuntimeNameInterner {
  fn len(&self) -> usize {
    self
      .table
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .len()
  }

  fn intern(&self, name: &str) -> RuntimeNameId {
    {
      let table = self.table.read().unwrap_or_else(PoisonError::into_inner);
      if let Some(id) = table.get(name) {
        return id;
      }
    }
    self
      .table
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .insert(name)
  }

  fn get(&self, name: &str) -> Option<RuntimeNameId> {
    self
      .table
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .get(name)
  }

  fn name(&self, id: RuntimeNameId) -> SmolStr {
    self
      .table
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .name(id)
  }

  /// Ends the collection phase: snapshots the names into the immutable table.
  fn freeze(&self) -> FrozenRuntimeNameInterner {
    FrozenRuntimeNameInterner {
      table: self
        .table
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone(),
    }
  }

  /// Starts a new collection phase from a frozen snapshot. Ids are kept, so
  /// runtime specs of incremental artifacts stay valid across rebuilds.
  fn unfreeze(frozen: &FrozenRuntimeNameInterner) -> Self {
    Self {
      table: RwLock::new(frozen.table.clone()),
    }
  }
}

/// The consumption-phase view of the runtime names: an immutable snapshot that
/// resolves ids to names by position and names to ids by lookup, so reads never
/// touch a concurrent structure.
pub struct FrozenRuntimeNameInterner {
  table: RuntimeNameTable,
}

impl FrozenRuntimeNameInterner {
  fn name(&self, id: RuntimeNameId) -> SmolStr {
    self.table.name(id)
  }

  fn get(&self, name: &str) -> Option<RuntimeNameId> {
    self.table.get(name)
  }

  /// A copy of this snapshot with `name` interned, used for names that show up
  /// after the collection phase (a JS API or a cache restore can add one).
  fn with_interned(&self, name: &str) -> Self {
    let mut table = self.table.clone();
    table.insert(name);
    Self { table }
  }
}

/// What a [`RuntimeNames`] handle currently points at.
enum RuntimeNamePhase {
  Collecting(RuntimeNameInterner),
  Frozen(FrozenRuntimeNameInterner),
}

/// The runtime names of one compiler, in whichever phase it currently is.
///
/// Runtime names come from the user's `entry` / `entry.runtime` configuration,
/// from `runtimeChunk`, and from a few internally synthesized names (worker
/// entries, the module executor). They are interned while the module graph and
/// the chunk graph are built and never removed, which is what makes
/// [`RuntimeNameId`] stable enough to be stored inside cached and incrementally
/// recovered [`RuntimeSpec`]s.
///
/// Compilations sharing a cache use the same name pool, including during
/// incremental rebuilds. The pool switches between two phases:
///
/// * **Collection**: [`RuntimeNames::unfreeze`] points it at a
///   [`RuntimeNameInterner`], which interns names concurrently while the module
///   graph and the chunk graph are built.
/// * **Consumption**: each compilation calls [`RuntimeNames::freeze`] after
///   building its chunk graph so subsequent reads use an immutable snapshot.
///   A parent or sibling can still intern new names into the shared pool.
///
/// The switch goes through an atomic pointer, so a rebuild can unfreeze the
/// snapshot back into the concurrent interner while specs of the previous build
/// keep resolving their ids through the same handle. A name interned during the
/// consumption phase (a JS API or a cache restore can introduce one) publishes a
/// new snapshot that includes it.
///
/// Switching phases takes the write side of `phase_lock` and interning into the
/// collection phase takes its read side, so a freeze cannot snapshot the
/// interner while an insertion is still in flight. Reads never take the lock.
pub struct RuntimeNames {
  phase: ArcSwap<RuntimeNamePhase>,
  phase_lock: RwLock<()>,
}

/// A phase transition applied through [`RuntimeNames::update_phase`].
#[derive(Clone, Copy)]
enum PhaseUpdate<'a> {
  Intern(&'a str),
  Unfreeze,
  Freeze,
}

impl PhaseUpdate<'_> {
  // Keep the shared phase transition one non-generic function instead of
  // inlining it into every `ArcSwap::rcu` closure.
  #[inline(never)]
  fn apply(self, phase: &Arc<RuntimeNamePhase>) -> Arc<RuntimeNamePhase> {
    match (self, &**phase) {
      (PhaseUpdate::Intern(name), RuntimeNamePhase::Frozen(frozen))
        if frozen.get(name).is_none() =>
      {
        Arc::new(RuntimeNamePhase::Frozen(frozen.with_interned(name)))
      }
      (PhaseUpdate::Unfreeze, RuntimeNamePhase::Frozen(frozen)) => Arc::new(
        RuntimeNamePhase::Collecting(RuntimeNameInterner::unfreeze(frozen)),
      ),
      (PhaseUpdate::Freeze, RuntimeNamePhase::Collecting(interner)) => {
        Arc::new(RuntimeNamePhase::Frozen(interner.freeze()))
      }
      _ => phase.clone(),
    }
  }
}

impl Default for RuntimeNames {
  fn default() -> Self {
    Self {
      phase: ArcSwap::from_pointee(RuntimeNamePhase::Collecting(RuntimeNameInterner::default())),
      phase_lock: RwLock::new(()),
    }
  }
}

impl std::fmt::Debug for RuntimeNames {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match &**self.phase.load() {
      RuntimeNamePhase::Collecting(interner) => f
        .debug_tuple("RuntimeNameInterner")
        .field(&interner.len())
        .finish(),
      RuntimeNamePhase::Frozen(frozen) => f
        .debug_tuple("FrozenRuntimeNameInterner")
        .field(&frozen.table.len())
        .finish(),
    }
  }
}

impl RuntimeNames {
  pub fn new() -> Self {
    Self::default()
  }

  /// Interns `name`, returning its stable id.
  pub fn intern(&self, name: &str) -> RuntimeNameId {
    loop {
      let collecting = {
        let phase = self.phase.load();
        match &**phase {
          RuntimeNamePhase::Collecting(_) => true,
          RuntimeNamePhase::Frozen(frozen) => {
            if let Some(id) = frozen.get(name) {
              return id;
            }
            false
          }
        }
      };
      if collecting {
        // Re-check under the read lock: a freeze cannot run while we insert.
        let _guard = self
          .phase_lock
          .read()
          .unwrap_or_else(PoisonError::into_inner);
        if let RuntimeNamePhase::Collecting(interner) = &**self.phase.load() {
          return interner.intern(name);
        }
        continue;
      }
      // A name interned after the freeze is missing from the snapshot; publish
      // a new snapshot that includes it.
      self.update_phase(PhaseUpdate::Intern(name));
    }
  }

  /// Looks up the id of an already interned name.
  pub fn get(&self, name: &str) -> Option<RuntimeNameId> {
    match &**self.phase.load() {
      RuntimeNamePhase::Collecting(interner) => interner.get(name),
      RuntimeNamePhase::Frozen(frozen) => frozen.get(name),
    }
  }

  /// The name of `id`.
  pub fn name(&self, id: RuntimeNameId) -> SmolStr {
    match &**self.phase.load() {
      RuntimeNamePhase::Collecting(interner) => interner.name(id),
      RuntimeNamePhase::Frozen(frozen) => frozen.name(id),
    }
  }

  /// Visits a snapshot of the runtime names in sorted-name order. The callback
  /// may intern more names without changing the current traversal.
  pub fn for_each_sorted_name(&self, mut f: impl FnMut(RuntimeNameId, &str)) {
    match &**self.phase.load() {
      RuntimeNamePhase::Collecting(interner) => {
        interner.freeze().table.for_each_sorted_name(&mut f)
      }
      RuntimeNamePhase::Frozen(frozen) => frozen.table.for_each_sorted_name(&mut f),
    }
  }

  /// Allows bulk registration for a new build while preserving existing ids.
  pub fn unfreeze(&self) {
    let _guard = self
      .phase_lock
      .write()
      .unwrap_or_else(PoisonError::into_inner);
    self.update_phase(PhaseUpdate::Unfreeze);
  }

  /// Publishes a snapshot for readers. Late registrations extend the snapshot.
  pub fn freeze(&self) {
    let _guard = self
      .phase_lock
      .write()
      .unwrap_or_else(PoisonError::into_inner);
    self.update_phase(PhaseUpdate::Freeze);
  }

  /// Applies a phase transition through a single `ArcSwap::rcu` call site so
  /// the update closure is only monomorphized once.
  fn update_phase(&self, update: PhaseUpdate<'_>) {
    self.phase.rcu(|phase| update.apply(phase));
  }

  fn with_table<T>(&self, read: impl FnOnce(&RuntimeNameTable) -> T) -> T {
    match &**self.phase.load() {
      RuntimeNamePhase::Collecting(interner) => read(
        &interner
          .table
          .read()
          .unwrap_or_else(PoisonError::into_inner),
      ),
      RuntimeNamePhase::Frozen(frozen) => read(&frozen.table),
    }
  }

  /// The display and identity keys of a runtime bitmap.
  fn keys_for_bits(&self, bits: &TinyBitSet) -> RuntimeSpecKeys {
    self.with_table(|table| table.keys_for_bits(bits))
  }

  /// The joined runtime name exposed by the JavaScript API.
  pub fn display_key(&self, bits: &TinyBitSet) -> RuntimeKey {
    self.keys_for_bits(bits).display
  }

  fn keys_from_names<'a>(names: impl Iterator<Item = &'a str> + Clone) -> RuntimeSpecKeys {
    let mut display = SmolStrBuilder::new();
    let mut needs_identity = false;
    for (index, name) in names.clone().enumerate() {
      if index > 0 {
        display.push('_');
      }
      if name.is_empty() || name.bytes().any(|b| b == b'_' || b == b'\\') {
        needs_identity = true;
      }
      display.push_str(name);
    }
    let display = display.finish();
    if !needs_identity {
      return RuntimeSpecKeys {
        display,
        identity: None,
      };
    }

    let mut identity = SmolStrBuilder::new();
    for (index, name) in names.enumerate() {
      if index > 0 {
        identity.push('_');
      }
      if name.is_empty() {
        // An empty name needs its own encoding so `{""}` does not collide with
        // the empty runtime set, whose key is the empty string.
        identity.push_str("\\0");
        continue;
      }
      for c in name.chars() {
        if c == '_' || c == '\\' {
          identity.push('\\');
        }
        identity.push(c);
      }
    }
    RuntimeSpecKeys {
      display,
      identity: Some(Box::new(identity.finish())),
    }
  }
}

/// The lazily built string keys of a [`RuntimeSpec`].
///
/// `identity` is only stored when it differs from the display key, i.e. when a
/// runtime name is empty or contains `_` or `\`.
#[derive(Debug, Clone, Default)]
struct RuntimeSpecKeys {
  display: RuntimeKey,
  identity: Option<Box<SmolStr>>,
}

impl RuntimeSpecKeys {
  fn identity(&self) -> &str {
    match &self.identity {
      Some(identity) => identity.as_str(),
      None => self.display.as_str(),
    }
  }
}

/// A bitmap in the ID space of the compilation's runtime name pool.
///
/// Equality and set operations compare IDs within that pool. Use [`Self::remap`]
/// when transferring a spec to a compiler with a different pool.
#[cacheable(with = Custom)]
#[derive(Debug, Clone, Default)]
#[cfg_attr(allocative, derive(rspack_allocative::Allocative))]
pub struct RuntimeSpec {
  bits: TinyBitSet,
  /// Lazily built display and identity keys. Cached together so the names are
  /// resolved and sorted at most once per spec; always kept in sync with `bits`
  /// by invalidating it on `extend`.
  #[cfg_attr(allocative, allocative(skip))]
  keys: OnceCell<Box<RuntimeSpecKeys>>,
}

/// A borrowed runtime and the pool that resolves its bit indices to names.
#[derive(Clone, Copy)]
pub struct RuntimeSpecRef<'a> {
  pub spec: &'a RuntimeSpec,
  pub names: &'a RuntimeNames,
}

impl std::fmt::Display for RuntimeSpecRef<'_> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    for (i, name) in self.spec.iter(self.names).enumerate() {
      if i != 0 {
        f.write_str(",")?;
      }
      f.write_str(name.as_str())?;
    }
    Ok(())
  }
}

impl RspackHash for RuntimeSpecRef<'_> {
  fn hash(&self, state: &mut RspackHasher) {
    hash_runtime_key(self.spec.identity_key(self.names), state);
  }
}

impl Hash for RuntimeSpec {
  fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
    self.bits.hash(state);
  }
}

impl PartialEq for RuntimeSpec {
  fn eq(&self, other: &Self) -> bool {
    self.bits == other.bits
  }
}

impl Eq for RuntimeSpec {}

fn hash_runtime_key(key: &str, state: &mut RspackHasher) {
  state.write(b"RuntimeSpec{key:");
  state.write(key.as_bytes());
  state.write(b"}");
}

impl RuntimeSpec {
  pub fn with_names<'a>(&'a self, names: &'a RuntimeNames) -> RuntimeSpecRef<'a> {
    RuntimeSpecRef { spec: self, names }
  }

  pub fn from_name(runtime_names: &RuntimeNames, name: &str) -> Self {
    Self::from_id(runtime_names.intern(name))
  }

  pub fn from_names<'a>(
    runtime_names: &RuntimeNames,
    names: impl IntoIterator<Item = &'a str>,
  ) -> Self {
    let mut bits = TinyBitSet::default();
    for name in names {
      bits.insert(runtime_names.intern(name).index());
    }
    Self::from_bits(bits)
  }

  /// Builds a spec from runtime names that are already interned, without
  /// interning unknown names.
  ///
  /// Unknown names are skipped: they cannot occur in any recorded runtime
  /// usage, so read-only queries that aggregate over the set observe the same
  /// result as for an unknown id. Use [`RuntimeSpec::lookup_names`] when an
  /// unknown name must make the whole lookup fail.
  pub fn from_known_names<'a>(
    runtime_names: &RuntimeNames,
    names: impl IntoIterator<Item = &'a str>,
  ) -> Self {
    let mut bits = TinyBitSet::default();
    for name in names {
      if let Some(id) = runtime_names.get(name) {
        bits.insert(id.index());
      }
    }
    Self::from_bits(bits)
  }

  /// Single-name variant of [`RuntimeSpec::from_known_names`].
  pub fn from_known_name(runtime_names: &RuntimeNames, name: &str) -> Self {
    match runtime_names.get(name) {
      Some(id) => Self::from_id(id),
      None => Self::default(),
    }
  }

  /// Looks up already interned runtime names without interning new ones,
  /// returning `None` when any name is unknown.
  ///
  /// Use this for lookups keyed by the exact runtime set (module hashes,
  /// code generation results); use [`RuntimeSpec::from_known_names`] for
  /// read-only usage queries that aggregate over the set.
  pub fn lookup_names<'a>(
    runtime_names: &RuntimeNames,
    names: impl IntoIterator<Item = &'a str>,
  ) -> Option<Self> {
    let mut bits = TinyBitSet::default();
    for name in names {
      bits.insert(runtime_names.get(name)?.index());
    }
    Some(Self::from_bits(bits))
  }

  /// Single-name variant of [`RuntimeSpec::lookup_names`].
  pub fn lookup_name(runtime_names: &RuntimeNames, name: &str) -> Option<Self> {
    let id = runtime_names.get(name)?;
    Some(Self::from_id(id))
  }

  pub fn from_id(id: RuntimeNameId) -> Self {
    let mut bits = TinyBitSet::default();
    bits.insert(id.index());
    Self::from_bits(bits)
  }

  pub fn from_ids(ids: impl IntoIterator<Item = RuntimeNameId>) -> Self {
    let mut bits = TinyBitSet::default();
    for id in ids {
      bits.insert(id.index());
    }
    Self::from_bits(bits)
  }

  fn from_bits(bits: TinyBitSet) -> Self {
    Self {
      bits,
      keys: OnceCell::new(),
    }
  }

  pub fn from_runtimes<'a>(runtimes: impl IntoIterator<Item = &'a RuntimeSpec>) -> Self {
    let mut bits = TinyBitSet::default();
    for runtime in runtimes {
      bits.union_assign(&runtime.bits);
    }
    Self::from_bits(bits)
  }

  /// Translates a spec across compiler name pools by name, preserving its members.
  pub fn remap(&self, source: &RuntimeNames, target: &RuntimeNames) -> Self {
    if std::ptr::eq(source, target) || self.is_empty() {
      return self.clone();
    }
    let mut bits = TinyBitSet::default();
    for name in self.iter(source) {
      bits.insert(target.intern(name.as_str()).index());
    }
    Self::from_bits(bits)
  }

  pub fn from_entry(
    runtime_names: &RuntimeNames,
    entry: &str,
    runtime: Option<&EntryRuntime>,
  ) -> Self {
    let name = match runtime {
      Some(EntryRuntime::String(s)) if !s.is_empty() => s.as_str(),
      _ => entry,
    };
    Self::from_name(runtime_names, name)
  }

  pub fn from_entry_options(runtime_names: &RuntimeNames, options: &EntryOptions) -> Option<Self> {
    let name = match &options.runtime {
      Some(EntryRuntime::String(s)) if !s.is_empty() => Some(s.as_str()),
      _ => options.name.as_deref(),
    };
    name.map(|name| Self::from_name(runtime_names, name))
  }

  pub fn bits(&self) -> &TinyBitSet {
    &self.bits
  }

  /// The ids of this spec, ordered by id.
  ///
  /// Ids are handed out in interning order, which depends on the order modules
  /// happened to be parsed, so this order is not stable across processes. Use
  /// [`RuntimeSpec::sorted_ids`] when the order is observable.
  #[inline]
  pub fn ids(&self) -> impl Iterator<Item = RuntimeNameId> + '_ {
    self.bits.iter().map(RuntimeNameId::from_index)
  }

  /// The ids of this spec, ordered by runtime name.
  pub fn sorted_ids(&self, names: &RuntimeNames) -> impl Iterator<Item = RuntimeNameId> + use<> {
    names
      .with_table(|table| table.sorted_ids(&self.bits))
      .into_iter()
  }

  #[inline]
  pub fn len(&self) -> usize {
    self.bits.len()
  }

  #[inline]
  pub fn is_empty(&self) -> bool {
    self.bits.is_empty()
  }

  pub fn contains(&self, names: &RuntimeNames, name: &str) -> bool {
    names.get(name).is_some_and(|id| self.contains_id(id))
  }

  #[inline]
  pub fn contains_id(&self, id: RuntimeNameId) -> bool {
    self.bits.contains(id.index())
  }

  /// The runtime names of this spec, ordered by name.
  pub fn iter(&self, runtime_names: &RuntimeNames) -> impl Iterator<Item = SmolStr> + use<> {
    runtime_names
      .with_table(|table| {
        table
          .sorted_ids(&self.bits)
          .into_iter()
          .map(|id| table.names_by_id[id.index()].clone())
          .collect::<SmallVec<[_; 4]>>()
      })
      .into_iter()
  }

  pub fn extend(&mut self, other: &Self) {
    if other.bits.is_empty() {
      return;
    }
    self.bits.union_assign(&other.bits);
    self.keys.take();
  }

  pub fn union(&self, other: &Self) -> Self {
    if self.is_empty() {
      return other.clone();
    }
    if other.is_empty() {
      return self.clone();
    }
    Self::from_bits(self.bits.union(&other.bits))
  }

  pub fn intersect(&self, other: &Self) -> Self {
    if self.is_empty() || other.is_empty() {
      return Self::default();
    }
    Self::from_bits(self.bits.intersect(&other.bits))
  }

  pub fn difference(&self, other: &Self) -> Self {
    if other.is_empty() {
      return self.clone();
    }
    Self::from_bits(self.bits.difference(&other.bits))
  }

  pub fn subtract(&self, other: &Self) -> Self {
    self.difference(other)
  }

  pub fn is_subset(&self, other: &Self) -> bool {
    self.bits.is_subset(&other.bits)
  }

  pub fn is_superset(&self, other: &Self) -> bool {
    other.is_subset(self)
  }

  pub fn is_disjoint(&self, other: &Self) -> bool {
    self.bits.is_disjoint(&other.bits)
  }

  pub fn as_str(&self, names: &RuntimeNames) -> &str {
    self.keys(names).display.as_str()
  }

  /// An unambiguous encoding of the runtime names: sorted by name, with `\` and
  /// `_` inside a name escaped by `\` and the names joined with `_`.
  ///
  /// Unlike [`RuntimeSpec::as_str`], `{a, b}` and `{a_b}` do not collide. Names
  /// without `_` or `\` encode to the same string as `as_str`. Used wherever a
  /// string has to identify the runtime set: cache keys, runtime module
  /// identifiers and deterministic output hashing.
  pub fn identity_key(&self, names: &RuntimeNames) -> &str {
    self.keys(names).identity()
  }

  fn keys(&self, names: &RuntimeNames) -> &RuntimeSpecKeys {
    self
      .keys
      .get_or_init(|| Box::new(names.keys_for_bits(&self.bits)))
  }
}

/// The on-disk representation of a [`RuntimeSpec`] is its runtime names, sorted.
///
/// Names (not bit indices) are persisted so cache entries stay valid when a
/// compiler has assigned different ids in another process. The runtime names
/// are read from the cacheable context, which is the one the current compiler
/// registered.
impl CustomConverter for RuntimeSpec {
  type Target = Vec<String>;

  fn serialize(&self, guard: &ContextGuard) -> CacheableResult<Self::Target> {
    let names = crate::cache::runtime_names_of(guard).ok_or(CacheableError::NoContext)?;
    Ok(self.iter(names).map(|name| name.to_string()).collect())
  }

  fn deserialize(data: Self::Target, guard: &ContextGuard) -> CacheableResult<Self> {
    let runtime_names = crate::cache::runtime_names_of(guard).ok_or(CacheableError::NoContext)?;
    Ok(RuntimeSpec::from_names(
      runtime_names,
      data.iter().map(String::as_str),
    ))
  }
}

pub type RuntimeKey = SmolStr;

pub type RuntimeKeyMap<T> = FxHashMap<RuntimeKey, T>;

/// A map keyed by a runtime set's bitmap, for keys that never leave the
/// compilation and therefore do not need a string form.
pub type RuntimeBitsMap<T> = FxHashMap<TinyBitSet, T>;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeMode {
  #[default]
  Empty = 0,
  SingleEntry = 1,
  Map = 2,
}

pub fn is_runtime_equal(a: &RuntimeSpec, b: &RuntimeSpec) -> bool {
  a == b
}

#[cacheable]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeCondition<T = RuntimeSpec> {
  Boolean(bool),
  Spec(T),
}

/// Init fragments are hashed outside a compilation and keep their condition by name.
pub type NamedRuntimeCondition = RuntimeCondition<Vec<String>>;

impl<T> RuntimeCondition<T> {
  pub fn map_spec<U>(&self, f: impl FnOnce(&T) -> U) -> RuntimeCondition<U> {
    match self {
      Self::Boolean(b) => RuntimeCondition::Boolean(*b),
      Self::Spec(s) => RuntimeCondition::Spec(f(s)),
    }
  }
}

impl RspackHash for NamedRuntimeCondition {
  fn hash(&self, state: &mut RspackHasher) {
    match self {
      Self::Boolean(b) => RspackHash::hash(b, state),
      Self::Spec(names) => {
        let mut names: SmallVec<[&str; 4]> = names.iter().map(String::as_str).collect();
        names.sort_unstable();
        names.dedup();
        hash_runtime_key(
          RuntimeNames::keys_from_names(names.iter().copied()).identity(),
          state,
        );
      }
    }
  }
}

impl RuntimeCondition {
  pub fn by_name(&self, names: &RuntimeNames) -> NamedRuntimeCondition {
    self.map_spec(|spec| spec.iter(names).map(|name| name.to_string()).collect())
  }

  pub fn update_hash(&self, names: &RuntimeNames, state: &mut RspackHasher) {
    match self {
      Self::Boolean(b) => RspackHash::hash(b, state),
      Self::Spec(s) => s.with_names(names).hash(state),
    }
  }

  pub fn as_spec(&self) -> Option<&RuntimeSpec> {
    if let Self::Spec(v) = self {
      Some(v)
    } else {
      None
    }
  }

  pub fn as_spec_mut(&mut self) -> Option<&mut RuntimeSpec> {
    if let Self::Spec(v) = self {
      Some(v)
    } else {
      None
    }
  }
}

pub fn merge_runtime(a: &RuntimeSpec, b: &RuntimeSpec) -> RuntimeSpec {
  a.union(b)
}

pub fn filter_runtime(
  runtime: Option<&RuntimeSpec>,
  filter: impl Fn(Option<&RuntimeSpec>) -> bool,
) -> RuntimeCondition {
  filter_runtime_with(runtime, &filter)
}

/// Shared implementation of [`filter_runtime`], outlined so the closure is not
/// monomorphized into every call site.
#[inline(never)]
fn filter_runtime_with(
  runtime: Option<&RuntimeSpec>,
  filter: &dyn Fn(Option<&RuntimeSpec>) -> bool,
) -> RuntimeCondition {
  match runtime {
    None => RuntimeCondition::Boolean(filter(None)),
    Some(runtime) if runtime.len() == 1 => RuntimeCondition::Boolean(filter(Some(runtime))),
    // An empty runtime spec has no names to resolve and matches no runtime.
    Some(runtime) if runtime.is_empty() => RuntimeCondition::Boolean(false),
    Some(runtime) => {
      let mut some = false;
      let mut every = true;
      let mut result = TinyBitSet::default();
      for id in runtime.ids() {
        let cur = RuntimeSpec::from_id(id);
        let v = filter(Some(&cur));
        if v {
          some = true;
          result.insert(id.index());
        } else {
          every = false;
        }
      }

      if !some {
        RuntimeCondition::Boolean(false)
      } else if every {
        RuntimeCondition::Boolean(true)
      } else {
        RuntimeCondition::Spec(RuntimeSpec::from_bits(result))
      }
    }
  }
}

/// assert the runtime condition is not `False`
pub fn merge_runtime_condition_non_false(
  a: &RuntimeCondition,
  b: &RuntimeCondition,
  runtime: Option<&RuntimeSpec>,
) -> RuntimeCondition {
  let merged = match (a, b) {
    (RuntimeCondition::Boolean(true), _) => return RuntimeCondition::Boolean(true),
    (RuntimeCondition::Boolean(false), _) => unreachable!(),
    (_, RuntimeCondition::Boolean(false)) => unreachable!(),
    (RuntimeCondition::Spec(_), RuntimeCondition::Boolean(true)) => {
      return RuntimeCondition::Boolean(true);
    }
    (RuntimeCondition::Spec(a), RuntimeCondition::Spec(b)) => merge_runtime(a, b),
  };
  if runtime.map_or_default(|spec| spec.len()) == merged.len() {
    return RuntimeCondition::Boolean(true);
  }
  RuntimeCondition::Spec(merged)
}

pub fn merge_runtime_condition(
  a: &RuntimeCondition,
  b: &RuntimeCondition,
  runtime: Option<&RuntimeSpec>,
) -> RuntimeCondition {
  let merged = match (a, b) {
    (RuntimeCondition::Boolean(false), _) => return b.clone(),
    (_, RuntimeCondition::Boolean(false)) => return a.clone(),
    (_, RuntimeCondition::Boolean(true)) | (RuntimeCondition::Boolean(true), _) => {
      return RuntimeCondition::Boolean(true);
    }
    (RuntimeCondition::Spec(a), RuntimeCondition::Spec(b)) => merge_runtime(a, b),
  };
  if runtime.map_or_default(|spec| spec.len()) == merged.len() {
    return RuntimeCondition::Boolean(true);
  }
  RuntimeCondition::Spec(merged)
}

pub fn subtract_runtime_condition(
  a: &RuntimeCondition,
  b: &RuntimeCondition,
  runtime: Option<&RuntimeSpec>,
) -> RuntimeCondition {
  let merged = match (a, b) {
    (_, RuntimeCondition::Boolean(true)) => return RuntimeCondition::Boolean(false),
    (_, RuntimeCondition::Boolean(false)) => return a.clone(),
    (RuntimeCondition::Boolean(false), _) => return RuntimeCondition::Boolean(false),
    (RuntimeCondition::Spec(a), RuntimeCondition::Spec(b)) => a.difference(b),
    (RuntimeCondition::Boolean(true), RuntimeCondition::Spec(b)) => {
      if let Some(a) = runtime {
        a.difference(b)
      } else {
        RuntimeSpec::default()
      }
    }
  };
  if merged.is_empty() {
    return RuntimeCondition::Boolean(false);
  }
  RuntimeCondition::Spec(merged)
}

pub fn get_runtime_key<'a>(runtime: &'a RuntimeSpec, names: &RuntimeNames) -> &'a RuntimeKey {
  &runtime.keys(names).display
}

/// Compares two runtime sets by their sorted runtime names.
///
/// This is an explicit name comparator for deterministic ordering (chunk and
/// module ids), not an `Ord` implementation: it is independent of interning
/// order and, unlike the joined display key, distinguishes `{a, b}` from
/// `{a_b}`.
pub fn compare_runtime(a: &RuntimeSpec, b: &RuntimeSpec, names: &RuntimeNames) -> Ordering {
  if a == b {
    return Ordering::Equal;
  }
  let ordering = a.as_str(names).cmp(b.as_str(names));
  if ordering != Ordering::Equal {
    return ordering;
  }
  // The display key is ambiguous when a name contains `_` or `\`; compare the
  // sorted names as a fallback so distinct sets never compare equal.
  a.iter(names).cmp(b.iter(names))
}

#[derive(Clone, Debug, Default)]
pub enum RuntimeSpecMap<T> {
  #[default]
  Empty,
  SingleEntry {
    runtime: TinyBitSet,
    value: T,
  },
  Map {
    index: RuntimeBitsMap<u32>,
    values: Vec<T>,
  },
}

impl<T: PartialEq> PartialEq for RuntimeSpecMap<T> {
  fn eq(&self, other: &Self) -> bool {
    match (self, other) {
      (RuntimeSpecMap::Empty, RuntimeSpecMap::Empty) => true,
      (
        RuntimeSpecMap::SingleEntry {
          runtime: a_runtime,
          value: a_value,
        },
        RuntimeSpecMap::SingleEntry {
          runtime: b_runtime,
          value: b_value,
        },
      ) => a_runtime == b_runtime && a_value == b_value,
      (
        RuntimeSpecMap::Map {
          index: a_index,
          values: a_values,
        },
        RuntimeSpecMap::Map {
          index: b_index,
          values: b_values,
        },
      ) => {
        a_index.len() == b_index.len()
          && a_index.iter().all(|(runtime, a_slot)| {
            let Some(&b_slot) = b_index.get(runtime) else {
              return false;
            };
            a_values[*a_slot as usize] == b_values[b_slot as usize]
          })
      }
      _ => false,
    }
  }
}

impl<T: Eq> Eq for RuntimeSpecMap<T> {}

impl<T> RuntimeSpecMap<T> {
  pub fn new() -> Self {
    Self::Empty
  }

  pub fn size(&self) -> usize {
    match self {
      RuntimeSpecMap::Empty => 0,
      RuntimeSpecMap::SingleEntry { .. } => 1,
      RuntimeSpecMap::Map { values, .. } => values.len(),
    }
  }

  pub fn get(&self, runtime: &RuntimeSpec) -> Option<&T> {
    match self {
      RuntimeSpecMap::Empty => None,
      RuntimeSpecMap::SingleEntry {
        runtime: single_runtime,
        value,
      } => {
        if single_runtime == runtime.bits() {
          Some(value)
        } else {
          None
        }
      }
      RuntimeSpecMap::Map { index, values } => index
        .get(runtime.bits())
        .map(|&slot| &values[slot as usize]),
    }
  }

  pub fn get_mut(&mut self, runtime: &RuntimeSpec) -> Option<&mut T> {
    match self {
      RuntimeSpecMap::Empty => None,
      RuntimeSpecMap::SingleEntry {
        runtime: single_runtime,
        value,
      } => {
        if single_runtime == runtime.bits() {
          Some(value)
        } else {
          None
        }
      }
      RuntimeSpecMap::Map { index, values } => index
        .get(runtime.bits())
        .map(|&slot| &mut values[slot as usize]),
    }
  }

  pub fn set(&mut self, runtime: TinyBitSet, value: T) {
    if let RuntimeSpecMap::Empty = self {
      *self = RuntimeSpecMap::SingleEntry { runtime, value };
      return;
    }
    if let RuntimeSpecMap::SingleEntry {
      runtime: single_runtime,
      value: single_value,
    } = self
      && *single_runtime == runtime
    {
      *single_value = value;
      return;
    }

    if let RuntimeSpecMap::SingleEntry { .. } = self {
      let old = std::mem::replace(self, RuntimeSpecMap::Empty);
      let RuntimeSpecMap::SingleEntry {
        runtime: single_runtime,
        value: single_value,
      } = old
      else {
        unreachable!()
      };
      let mut index = FxHashMap::default();
      index.insert(single_runtime, 0);
      index.insert(runtime, 1);
      *self = RuntimeSpecMap::Map {
        index,
        values: vec![single_value, value],
      };
      return;
    }

    if let RuntimeSpecMap::Map { index, values } = self {
      match index.entry(runtime) {
        hash_map::Entry::Occupied(entry) => {
          values[*entry.get() as usize] = value;
        }
        hash_map::Entry::Vacant(entry) => {
          let slot = values.len() as u32;
          values.push(value);
          entry.insert(slot);
        }
      }
    }
  }

  pub fn values(&self) -> RuntimeSpecMapValues<'_, T> {
    match self {
      RuntimeSpecMap::Empty => RuntimeSpecMapValues::Empty,
      RuntimeSpecMap::SingleEntry { value, .. } => {
        RuntimeSpecMapValues::SingleEntry(std::iter::once(value))
      }
      RuntimeSpecMap::Map { values, .. } => RuntimeSpecMapValues::Map(values.iter()),
    }
  }

  pub fn iter(&self) -> RuntimeSpecMapIter<'_, T> {
    match self {
      RuntimeSpecMap::Empty => RuntimeSpecMapIter::Empty,
      RuntimeSpecMap::SingleEntry { runtime, value } => {
        RuntimeSpecMapIter::SingleEntry(Some((runtime, value)).into_iter())
      }
      RuntimeSpecMap::Map { index, values } => RuntimeSpecMapIter::Map {
        index: index.iter(),
        values,
      },
    }
  }
}

pub enum RuntimeSpecMapValues<'a, T> {
  Empty,
  SingleEntry(std::iter::Once<&'a T>),
  Map(std::slice::Iter<'a, T>),
}

impl<'a, T> Iterator for RuntimeSpecMapValues<'a, T> {
  type Item = &'a T;

  fn next(&mut self) -> Option<Self::Item> {
    match self {
      RuntimeSpecMapValues::Empty => None,
      RuntimeSpecMapValues::SingleEntry(i) => i.next(),
      RuntimeSpecMapValues::Map(i) => i.next(),
    }
  }

  fn size_hint(&self) -> (usize, Option<usize>) {
    match self {
      RuntimeSpecMapValues::Empty => (0, Some(0)),
      RuntimeSpecMapValues::SingleEntry(i) => i.size_hint(),
      RuntimeSpecMapValues::Map(i) => i.size_hint(),
    }
  }
}

pub enum RuntimeSpecMapIter<'a, T> {
  Empty,
  SingleEntry(std::option::IntoIter<(&'a TinyBitSet, &'a T)>),
  Map {
    index: hash_map::Iter<'a, TinyBitSet, u32>,
    values: &'a [T],
  },
}

impl<'a, T> Iterator for RuntimeSpecMapIter<'a, T> {
  type Item = (&'a TinyBitSet, &'a T);

  fn next(&mut self) -> Option<Self::Item> {
    match self {
      RuntimeSpecMapIter::Empty => None,
      RuntimeSpecMapIter::SingleEntry(i) => i.next(),
      RuntimeSpecMapIter::Map { index, values } => index
        .next()
        .map(|(runtime, &slot)| (runtime, &values[slot as usize])),
    }
  }

  fn size_hint(&self) -> (usize, Option<usize>) {
    match self {
      RuntimeSpecMapIter::Empty => (0, Some(0)),
      RuntimeSpecMapIter::SingleEntry(i) => i.size_hint(),
      RuntimeSpecMapIter::Map { index, .. } => index.size_hint(),
    }
  }
}

#[derive(Default, Debug)]
pub struct RuntimeSpecSet {
  set: FxHashSet<RuntimeSpec>,
}

impl RuntimeSpecSet {
  pub fn set(&mut self, runtime: RuntimeSpec) {
    self.set.insert(runtime);
  }

  pub fn contains(&self, runtime: &RuntimeSpec) -> bool {
    self.set.contains(runtime)
  }

  pub fn values(&self) -> std::collections::hash_set::Iter<'_, RuntimeSpec> {
    self.set.iter()
  }

  pub fn len(&self) -> usize {
    self.set.len()
  }

  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }
}
