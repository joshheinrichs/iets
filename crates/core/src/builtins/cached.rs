//! `builtins.cached` and `builtins.addressed`: a closed function applied to
//! hashed inputs (docs/explanation/cached-calls.md).

use super::{Registry, paths, sealed_globals};
use crate::callstore::CallStore;
use crate::compile::cache::sealed_function;
use crate::compile::{Globals, ir::LambdaIr};
use crate::eval::{ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::parallel::force::{self, fanout_attrs_identify, fanout_list_identify};
use crate::parallel::shared::SharedMap;
use crate::runtime::{AttrsObj, Ctx, ListObj, PrimFn, Seal, Value, Word, split_built};
use crate::store::drv::{DrvHash, DrvHashKind};
use crate::store::hash::{Hash, HashAlgo};
use crate::store::path::StorePath;
use crate::syntax::symbol::{FxHashMap, FxHashSet, Sym};
use crate::trace::key::BUILD_ID;
use blake3::Hasher;
use std::collections::{BTreeMap, BTreeSet};
use std::str::from_utf8;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

pub const ADDRESSED: &str = "__addressed";

pub fn register(r: &mut Registry) {
    r.op("__cached", 2, cached);
    r.op(ADDRESSED, 2, addressed);
}

/// What the calls of a run share.
#[derive(Clone)]
pub struct Calls {
    store: Option<Arc<CallStore>>,
    /// The names of code in a call.
    world: Arc<OnceLock<Globals>>,
    /// The function of a call -> its hash, and the function to run.
    functions: SharedMap<usize, (blake3::Hash, Word)>,
    /// The lint settings, which decide what a call prints.
    lints: Arc<OnceLock<String>>,
    /// A set, a list or what `addressed` returned, by its word -> its hash,
    /// and the value a call gets for it.
    identities: SharedMap<u64, Identity>,
    /// The ones this fiber looked up or made.
    own: Memo,
    /// The hash of a call -> its result, a thunk.
    results: SharedMap<blake3::Hash, Word>,
    /// A store path in a result that was found on disk -> the calls that make
    /// it, as unevaluated applications.
    makers: SharedMap<StorePath, Vec<Word>>,
    /// Messages printed so far. A call that prints is not stored.
    messages: Arc<AtomicU64>,
    /// Calls of `cached` that were found on disk, and those that ran.
    found: Arc<AtomicU64>,
    ran: Arc<AtomicU64>,
    drv_fn: Option<Word>,
}

type Identity = (blake3::Hash, Word);

/// A clone is for a fresh fiber, which fills its own.
#[derive(Default)]
struct Memo(FxHashMap<u64, Identity>);

impl Clone for Memo {
    fn clone(&self) -> Memo {
        Memo::default()
    }
}

impl Calls {
    pub(crate) fn new(store: Option<Arc<CallStore>>) -> Calls {
        Calls {
            store,
            world: Default::default(),
            functions: Default::default(),
            lints: Default::default(),
            identities: Default::default(),
            own: Memo::default(),
            results: Default::default(),
            makers: Default::default(),
            messages: Default::default(),
            found: Default::default(),
            ran: Default::default(),
            drv_fn: None,
        }
    }

    /// Only code of a call asks, and `function` made the names before it ran.
    pub(crate) fn world(&self) -> &Globals {
        self.world.get().expect("a cached call makes its globals")
    }

    pub(crate) fn note_message(&self) {
        self.messages.fetch_add(1, Ordering::Relaxed);
    }

    /// Where the hashes of local trees are kept, in a run that has made a call.
    pub(crate) fn tree_store(&self) -> Option<Arc<CallStore>> {
        self.world.get()?;
        self.store.clone()
    }

    /// The end of a run: what its calls returned goes to disk.
    pub(crate) fn flush(&self) {
        if let Some(store) = &self.store {
            store.flush();
        }
    }

    /// The hash of `w` and the value a call gets for it, once it has one.
    pub(crate) fn known(&mut self, w: Word) -> Option<Identity> {
        if let Some(i) = self.own.0.get(&w.bits()) {
            return Some(*i);
        }
        let found = self.identities.get(&w.bits())?;
        self.own.0.insert(w.bits(), found);
        Some(found)
    }

    fn learn(&mut self, words: [Word; 2], identity: Identity) {
        let mut shared = self.identities.lock();
        for w in words {
            let i = *shared.entry(w.bits()).or_insert(identity);
            self.own.0.insert(w.bits(), i);
        }
    }
}

fn cached(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let call = call(ev, b"cached", args, pos)?;
    let result = shared_result(ev, "cached", cached_result, call);
    ev.force(result)
}

fn addressed(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let call = call(ev, b"addressed", args, pos)?;
    let result = shared_result(ev, "addressed", addressed_result, call);
    ev.force(result)
}

struct Call {
    hash: blake3::Hash,
    /// The function applied to the inputs.
    application: Word,
}

fn call(ev: &mut Evaluator, builtin: &[u8], args: &[Word], pos: Pos) -> EvalResult<Call> {
    let inputs = ev.force_attrs(args[0], pos, "while evaluating the inputs of a cached call")?;
    let f = ev.force(args[1])?;
    let Value::Lambda(l) = f.view() else {
        return ev.type_error("a function", f, pos, "while evaluating a cached call");
    };
    let (f_hash, f) = function(ev, l.lam)?;
    let mut text = Vec::new();
    let inputs = identify_attrs(ev, &mut text, Word::from_ref(inputs), inputs)?;
    let lints = ev.calls.lints.get_or_init(|| match ev.lint_enabled {
        0 => String::new(),
        _ => ev.lint_config().key(),
    });
    let mut h = Hasher::new();
    for part in [
        builtin,
        BUILD_ID.as_bytes(),
        &ev.store_dir,
        lints.as_bytes(),
        f_hash.as_bytes(),
        &text,
    ] {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    Ok(Call {
        hash: h.finalize(),
        application: ev.arena.mk_thunk_app(f, inputs),
    })
}

/// The one thunk of a call in this run: whoever asks for the same call waits
/// for it.
fn shared_result(ev: &mut Evaluator, name: &'static str, run: PrimFn, call: Call) -> Word {
    if let Some(w) = ev.calls.results.get(&call.hash) {
        return w;
    }
    let sym = ev.sym(name.as_bytes());
    let op = ev.arena.mk_primop(name, 2, run, sym, false);
    let hash = ev.arena.alloc_bytes(call.hash.as_bytes());
    let hash = ev.arena.mk_string_static(hash, &[]);
    let w = ev.arena.mk_thunk_app2(op, call.application, hash);
    ev.calls.results.get_or_insert(call.hash, w)
}

fn cached_result(ev: &mut Evaluator, args: &[Word], _pos: Pos) -> EvalResult<Word> {
    let [application, hash] = args else {
        unreachable!("the arity is 2")
    };
    let key = *hash_of(*hash).as_bytes();
    let store = ev.calls.store.clone();
    if let Some(store) = &store
        && let Some(bytes) = store.read(&key)
        && let Some(w) = decode(ev, &bytes, *application)
    {
        ev.calls.found.fetch_add(1, Ordering::Relaxed);
        return Ok(w);
    }
    let before = ev.calls.messages.load(Ordering::Relaxed);
    let (w, bytes) = evaluate(ev, *application)?;
    if let Some(store) = &store
        && ev.calls.messages.load(Ordering::Relaxed) == before
    {
        store.write(key, bytes);
    }
    Ok(w)
}

/// The hash that `shared_result` gave a call's thunk.
fn hash_of(w: Word) -> blake3::Hash {
    let bytes = w.as_string().expect("a hash is a string").bytes;
    blake3::Hash::from_slice(bytes).expect("a hash is 32 bytes long")
}

/// Runs a call to the end: its result as `decode` gives it, and the entry.
fn evaluate(ev: &mut Evaluator, application: Word) -> EvalResult<(Word, Vec<u8>)> {
    let made = identify(ev, &mut Vec::new(), application)
        .and_then(|w| Ok((w, encode(ev, w)?)))
        .map_err(|mut e| {
            e.add_trace(Pos::NONE, "while evaluating the result of a cached call");
            e
        })?;
    ev.calls.ran.fetch_add(1, Ordering::Relaxed);
    Ok(made)
}

/// The `calls:` line of `--timings`.
pub fn report_timings(ev: &Evaluator) {
    let [found, ran] = [&ev.calls.found, &ev.calls.ran].map(|n| n.load(Ordering::Relaxed));
    if found + ran > 0 {
        errln!("calls: {found} found, {ran} run");
    }
}

fn addressed_result(ev: &mut Evaluator, args: &[Word], _pos: Pos) -> EvalResult<Word> {
    let w = ev.force(args[0])?;
    let own = match w.view() {
        Value::Attrs(a) => !a.is_empty(),
        Value::List(l) => l.len > 0,
        Value::Lambda(_) | Value::PrimOpApp(_) => true,
        _ => false,
    };
    if own {
        let hash = hash_of(args[1]);
        let result = ev.calls.results.get(&hash).unwrap_or(w);
        ev.calls.learn([w; 2], (hash, result));
    }
    Ok(w)
}

/// The hash of a call's function, and the function as sealed code.
fn function(ev: &mut Evaluator, lam: &'static LambdaIr) -> EvalResult<(blake3::Hash, Word)> {
    let key = lam as *const LambdaIr as usize;
    if let Some(f) = ev.calls.functions.get(&key) {
        return Ok(f);
    }
    if let Some(name) = lam.outside {
        bail!(
            ErrorKind::Eval,
            lam.pos,
            "the function of a cached call uses the variable '{}' from outside it; pass the value \
             as an input",
            String::from_utf8_lossy(ev.interner.name(name))
        );
    }
    if ev.calls.world.get().is_none() {
        let world = sealed_globals(ev);
        let _ = ev.calls.world.set(world);
    }
    let Some((sealed, text)) = sealed_function(ev, lam) else {
        bail!(
            ErrorKind::Eval,
            lam.pos,
            "the function of a cached call uses a builtin that only an impure evaluation has"
        );
    };
    let env = match lam.base {
        0 => ev.root_env,
        // the slots of the lambda around it, which it does not read
        n => {
            let env = ev.arena.alloc_env(Some(ev.root_env), n as usize);
            env.slots_n(n as usize)
                .iter()
                .for_each(|c| c.set(Word::NULL));
            env
        }
    };
    let f = (blake3::hash(&text), ev.arena.mk_lambda(env, sealed));
    Ok(ev.calls.functions.get_or_insert(key, f))
}

/// How a value starts in the text that is hashed, and in an entry.
mod tag {
    pub const NULL: u8 = 0;
    pub const FALSE: u8 = 1;
    pub const TRUE: u8 = 2;
    pub const INT: u8 = 3;
    pub const FLOAT: u8 = 4;
    pub const STRING: u8 = 5;
    /// A path input: the store path of its copy.
    pub const INPUT: u8 = 6;
    /// A path that was a store path before.
    pub const PATH: u8 = 7;
    pub const LIST: u8 = 8;
    pub const ATTRS: u8 = 9;
    pub const DERIVATION: u8 = 10;
    /// A set or list by its hash, or what an entry has already by its place.
    pub const KNOWN: u8 = 11;
    /// A string that is a store path, and has only itself in its context.
    pub const STORE_PATH: u8 = 12;

    pub const OPAQUE: u8 = 0;
    pub const DRV_DEEP: u8 = 1;
    pub const BUILT: u8 = 2;
}

fn put_len(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_len(out, b.len());
    out.extend_from_slice(b);
}

fn put_ctx(out: &mut Vec<u8>, ctx: &[Ctx]) {
    put_len(out, ctx.iter().filter(|c| c.is_store()).count());
    for c in ctx {
        match c {
            Ctx::Opaque(p) => {
                out.push(tag::OPAQUE);
                put_bytes(out, p);
            }
            Ctx::DrvDeep(p) => {
                out.push(tag::DRV_DEEP);
                put_bytes(out, p);
            }
            Ctx::Built { drv, output } => {
                out.push(tag::BUILT);
                put_bytes(out, drv);
                put_bytes(out, output);
            }
            Ctx::Impure(_) => {}
        }
    }
}

/// The text of a value that holds no other one.
fn put_scalar(out: &mut Vec<u8>, w: Word) -> bool {
    match w.view() {
        Value::Null => out.push(tag::NULL),
        Value::Bool(false) => out.push(tag::FALSE),
        Value::Bool(true) => out.push(tag::TRUE),
        Value::Int(i) => {
            out.push(tag::INT);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Float(f) => {
            out.push(tag::FLOAT);
            out.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        Value::String(s) if matches!(s.ctx, [Ctx::Opaque(p)] if *p == s.bytes) => {
            out.push(tag::STORE_PATH);
            put_bytes(out, s.bytes);
        }
        Value::String(s) => {
            out.push(tag::STRING);
            put_bytes(out, s.bytes);
            put_ctx(out, s.ctx);
        }
        Value::Path(p) => {
            out.push(match p.seal {
                Seal::Input => tag::INPUT,
                _ => tag::PATH,
            });
            put_bytes(out, p.path);
        }
        _ => return false,
    }
    true
}

/// Appends what identifies `w` to `out`, and gives the value a call gets for
/// it: forced, with no positions, a path as its store path, a derivation as
/// `import` of its `.drv` gives it. A result of `addressed` stays as it is.
pub(crate) fn identify(ev: &mut Evaluator, out: &mut Vec<u8>, w: Word) -> EvalResult<Word> {
    let w = ev.force(w)?;
    if put_plain(out, w) {
        return Ok(w);
    }
    if let Some((hash, w)) = ev.calls.known(w) {
        out.push(tag::KNOWN);
        out.extend_from_slice(hash.as_bytes());
        return Ok(w);
    }
    // the text of a set or a list is in `out` until its hash replaces it
    let start = out.len();
    let effects = ev.par.effects;
    ev.enter_call(Pos::NONE)?;
    let made = match w.view() {
        Value::List(l) => identify_list(ev, out, w, l),
        Value::Attrs(a) => identify_set(ev, out, w, a),
        _ => {
            ev.call_depth -= 1;
            let w = plain(ev, w)?;
            put_scalar(out, w);
            return Ok(w);
        }
    };
    ev.call_depth -= 1;
    let made = made?;
    if out.len() - start <= INLINE {
        return Ok(made);
    }
    let hash = blake3::hash(&out[start..]);
    out.truncate(start);
    out.push(tag::KNOWN);
    out.extend_from_slice(hash.as_bytes());
    // the demand path has to come by the effects below `w` itself
    if ev.par.effects != effects {
        force::require_demand(ev)?;
    }
    ev.calls.learn([made, w], (hash, made));
    Ok(made)
}

/// A set or a list with no more text than this stays in the text around it:
/// hashing it and looking it up again costs more than walking it.
const INLINE: usize = 256;

/// The common values that a call gets as they are.
fn put_plain(out: &mut Vec<u8>, w: Word) -> bool {
    match w.view() {
        Value::String(s) if s.ctx.is_empty() => {}
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) => {}
        _ => return false,
    }
    put_scalar(out, w)
}

/// A value that is no set or list, as a call gets it.
fn plain(ev: &mut Evaluator, w: Word) -> EvalResult<Word> {
    match w.view() {
        Value::String(s) => {
            for c in s.ctx {
                if let Ctx::Opaque(p) = c {
                    declare(ev, p);
                }
            }
            if s.ctx.iter().all(Ctx::is_store) {
                return Ok(w);
            }
            let ctx: Vec<Ctx> = s.ctx.iter().filter(|c| c.is_store()).copied().collect();
            Ok(ev.arena.mk_string_ctx(s.bytes, &ctx))
        }
        Value::Path(p) if p.seal == Seal::Input => Ok(w),
        Value::Path(p) if paths::is_store_path(p.path) => {
            if p.seal.is_sealed() {
                return Ok(w);
            }
            declare(ev, p.path);
            Ok(ev.arena.mk_path(p.path, Seal::Sealed))
        }
        Value::Path(p) => {
            let sp = ev.path_in_store(p, Pos::NONE)?;
            Ok(ev.arena.mk_path(sp, Seal::Input))
        }
        Value::Lambda(_) | Value::PrimOp(_) | Value::PrimOpApp(_) => {
            let pos = match w.view() {
                Value::Lambda(l) => l.lam.pos,
                _ => Pos::NONE,
            };
            bail!(
                ErrorKind::Type,
                pos,
                "a function has no content to identify it by; write it inside the cached call, or \
                 pass it in the result of 'builtins.addressed'"
            )
        }
        _ => Ok(w),
    }
}

/// An impure evaluation can name any store path that is there. As an input,
/// it can be read by the call.
fn declare(ev: &mut Evaluator, path: &[u8]) {
    if let Some((Ok(sp), b"")) = paths::to_store_path(path)
        && !ev.confined()
        && ev.known.get(&sp).is_none()
        && sp.on_disk().exists()
    {
        ev.known.add_on_disk(sp);
    }
}

fn identify_list(
    ev: &mut Evaluator,
    text: &mut Vec<u8>,
    w: Word,
    list: &'static ListObj,
) -> EvalResult<Word> {
    fanout_list_identify(ev, list);
    let cells = list.cells();
    text.push(tag::LIST);
    put_len(text, cells.len());
    let mut items = Vec::with_capacity(cells.len());
    for (i, c) in cells.iter().enumerate() {
        items.push(identify(ev, text, c.get()).map_err(|mut e| {
            e.add_list_trace(Pos::NONE, i);
            e
        })?);
    }
    let same = cells.iter().zip(&items).all(|(c, i)| c.get() == *i);
    Ok(if same { w } else { ev.mk_list(&items) })
}

fn identify_set(
    ev: &mut Evaluator,
    text: &mut Vec<u8>,
    w: Word,
    attrs: &'static AttrsObj,
) -> EvalResult<Word> {
    if let Some(drv) = Drv::of(ev, w, attrs)? {
        drv.put(text);
        return drv.value(ev);
    }
    let kind = ev.sym(b"_type");
    if let Some(kind) = attrs.get(kind)
        && let Value::String(s) = ev.force_cell(&kind.cell)?.view()
        && s.bytes == b"flake"
    {
        bail!(
            ErrorKind::Type,
            kind.pos,
            "a flake cannot be an input of a cached call; pass its 'outPath'"
        );
    }
    identify_attrs(ev, text, w, attrs)
}

fn identify_attrs(
    ev: &mut Evaluator,
    text: &mut Vec<u8>,
    w: Word,
    attrs: &'static AttrsObj,
) -> EvalResult<Word> {
    fanout_attrs_identify(ev, attrs);
    // by name: the order of the symbols depends on the run
    let mut entries: Vec<_> = attrs.iter().collect();
    entries.sort_by(|a, b| {
        let names = &ev.interner;
        names.name(a.sym).cmp(names.name(b.sym))
    });
    text.push(tag::ATTRS);
    put_len(text, entries.len());
    let mut same = true;
    let mut made = Vec::with_capacity(entries.len());
    for a in entries {
        put_bytes(text, ev.interner.name(a.sym));
        let v = identify(ev, text, a.cell.get()).map_err(|mut e| {
            let name = ev.interner.name_str(a.sym);
            e.add_trace(a.pos, format!("while evaluating the attribute '{name}'"));
            e
        })?;
        same &= a.pos.is_none() && a.cell.get() == v;
        made.push((a.sym, Pos::NONE, v));
    }
    if same {
        return Ok(w);
    }
    ev.mk_attrs(&mut made, Pos::NONE)
}

/// What a call gets of a derivation.
struct Drv {
    drv_path: Word,
    name: Word,
    /// `outputName` and `outputSpecified` of the set itself.
    output: Word,
    specified: bool,
    outputs: Vec<Output>,
}

struct Output {
    name: Word,
    path: Word,
    specified: bool,
}

impl Drv {
    /// `None` for a set that is no derivation, or one that only looks like
    /// it and has no `.drv`.
    fn of(ev: &mut Evaluator, w: Word, attrs: &'static AttrsObj) -> EvalResult<Option<Drv>> {
        if attrs.get(ev.s.drv_path).is_none() || !ev.is_derivation(w)? {
            return Ok(None);
        }
        let outputs_sym = ev.sym(b"outputs");
        let names: Vec<Word> = match attrs.get(outputs_sym) {
            Some(a) => {
                let l = ev.force_list(a.cell.get(), a.pos, "while evaluating 'outputs'")?;
                l.cells().iter().map(|c| c.get()).collect()
            }
            None => vec![ev.mk_string(b"out")],
        };
        let output = Self::member(ev, attrs, b"outputName")?;
        let out_path = Self::member(ev, attrs, b"outPath")?;
        let mut outputs = Vec::with_capacity(names.len());
        for name in names {
            let name = Self::string(ev, name)?;
            let sym = ev.force_sym(name, Pos::NONE, "while evaluating an output name")?;
            let Some(set) = attrs.get(sym) else {
                bail!(
                    ErrorKind::MissingAttr,
                    Pos::NONE,
                    "a derivation has no attribute for its output '{}'",
                    ev.interner.name_str(sym)
                );
            };
            let set = ev.force_attrs(set.cell.get(), set.pos, "while evaluating an output")?;
            outputs.push(Output {
                name,
                path: Self::member(ev, set, b"outPath")?,
                specified: Self::is_specified(ev, set)?,
            });
        }
        // the value that a call gets has no place for another one
        let text = |w: Word| w.as_string().map(|s| s.bytes);
        if (outputs.iter()).any(|o| text(o.name) == text(output) && text(o.path) != text(out_path))
        {
            bail!(
                ErrorKind::Type,
                Pos::NONE,
                "a derivation whose 'outPath' was replaced cannot be an input or a result of a \
                 cached call; pass its 'outPath'"
            );
        }
        Ok(Some(Drv {
            drv_path: Self::member(ev, attrs, b"drvPath")?,
            name: Self::member(ev, attrs, b"name")?,
            output,
            specified: Self::is_specified(ev, attrs)?,
            outputs,
        }))
    }

    fn string(ev: &mut Evaluator, w: Word) -> EvalResult<Word> {
        ev.force_string(w, Pos::NONE, "while evaluating a derivation attribute")?;
        let w = ev.force(w)?;
        plain(ev, w)
    }

    fn member(ev: &mut Evaluator, set: &'static AttrsObj, name: &[u8]) -> EvalResult<Word> {
        let sym = ev.sym(name);
        let Some(a) = set.get(sym) else {
            bail!(
                ErrorKind::MissingAttr,
                Pos::NONE,
                "a derivation has no attribute '{}'",
                String::from_utf8_lossy(name)
            );
        };
        Self::string(ev, a.cell.get())
    }

    fn is_specified(ev: &mut Evaluator, set: &'static AttrsObj) -> EvalResult<bool> {
        let sym = ev.sym(b"outputSpecified");
        match set.get(sym) {
            Some(a) => ev.force_bool(a.cell.get(), a.pos, "while evaluating 'outputSpecified'"),
            None => Ok(false),
        }
    }

    fn put(&self, out: &mut Vec<u8>) {
        out.push(tag::DERIVATION);
        for w in [self.drv_path, self.name, self.output] {
            put_scalar(out, w);
        }
        out.push(u8::from(self.specified));
        put_len(out, self.outputs.len());
        for o in &self.outputs {
            put_scalar(out, o.name);
            put_scalar(out, o.path);
            out.push(u8::from(o.specified));
        }
    }

    fn value(&self, ev: &mut Evaluator) -> EvalResult<Word> {
        let mut names = Vec::with_capacity(self.outputs.len());
        let mut paths = Vec::with_capacity(self.outputs.len());
        let mut specified = Vec::with_capacity(self.outputs.len());
        for o in &self.outputs {
            let sym = ev.force_sym(o.name, Pos::NONE, "while evaluating an output name")?;
            names.push(o.name);
            paths.push((sym, Pos::NONE, o.path));
            specified.push((sym, Pos::NONE, Word::from_bool(o.specified)));
        }
        let names = ev.mk_list(&names);
        let paths = ev.mk_attrs(&mut paths, Pos::NONE)?;
        let specified = ev.mk_attrs(&mut specified, Pos::NONE)?;
        let mut fields: Vec<_> = [
            (&b"drvPath"[..], self.drv_path),
            (b"name", self.name),
            (b"outputs", names),
            (b"paths", paths),
            (b"specified", specified),
        ]
        .into_iter()
        .map(|(name, w)| (ev.sym(name), Pos::NONE, w))
        .collect();
        let fields = ev.mk_attrs(&mut fields, Pos::NONE)?;
        let f = match ev.calls.drv_fn {
            Some(f) => f,
            None => {
                let ir =
                    ev.compile_internal("«cached-derivation»".as_bytes(), CACHED_DERIVATION)?;
                let f = ev.eval(ev.root_env, ir)?;
                ev.calls.drv_fn = Some(f);
                f
            }
        };
        let args = [fields, self.output, Word::from_bool(self.specified)];
        ev.apply(f, &args, Pos::NONE)
    }
}

/// The shape of `IMPORTED_DRV_TO_DERIVATION`, with the `outputSpecified` that
/// nixpkgs gives the outputs of its derivations.
const CACHED_DERIVATION: &[u8] = b"{ drvPath, name, outputs, paths, specified }:
let
  common = builtins.listToAttrs (map (o: { name = o; value = each o; }) outputs) // {
    all = map each outputs;
    inherit drvPath name outputs;
    type = \"derivation\";
  };
  each = o: output o specified.${o};
  output = o: isSpecified: common // {
    outPath = paths.${o};
    outputName = o;
  } // (if isSpecified then { outputSpecified = true; } else { });
in
output
";

/// The entry of a result that `identify` made: the hash of each derivation
/// it names, which a derivation that depends on one needs, then the value.
fn encode(ev: &mut Evaluator, w: Word) -> EvalResult<Vec<u8>> {
    let mut e = Encoder::default();
    e.value(ev, w)?;
    let mut out = Vec::with_capacity(e.out.len() + 128 * e.drvs.len());
    let hashes = ev.drv.hash_cache.lock().unwrap();
    let found: Vec<_> = (e.drvs.iter())
        .filter_map(|p| Some((p, hashes.get(p)?)))
        .filter(|(_, h)| h.hashes.values().all(|h| h.algo == HashAlgo::Sha256))
        .collect();
    put_len(&mut out, found.len());
    for (p, h) in found {
        put_bytes(&mut out, p.base_name().as_bytes());
        out.push(u8::from(h.kind == DrvHashKind::Deferred));
        put_len(&mut out, h.hashes.len());
        for (output, hash) in &h.hashes {
            put_bytes(&mut out, output.as_bytes());
            out.extend_from_slice(hash.bytes());
        }
    }
    out.extend_from_slice(&e.out);
    Ok(out)
}

#[derive(Default)]
struct Encoder {
    out: Vec<u8>,
    /// The strings, sets and lists written so far, and their place among them.
    seen: FxHashMap<u64, u32>,
    made: u32,
    /// The attribute names written so far, in the same way.
    names: FxHashMap<Sym, u32>,
    drvs: BTreeSet<StorePath>,
}

impl Encoder {
    fn note_drvs(&mut self, w: Word) {
        if let Value::String(s) = w.view() {
            self.drvs.extend(s.ctx.iter().filter_map(|c| match c {
                Ctx::Built { drv, .. } => store_path(split_built(drv).1),
                _ => None,
            }));
        }
    }

    fn value(&mut self, ev: &mut Evaluator, w: Word) -> EvalResult<()> {
        // the value that `addressed_result` gives a call
        if w.is_thunk() {
            bail!(
                ErrorKind::Type,
                Pos::NONE,
                "the result of a cached call holds a result of 'builtins.addressed'"
            );
        }
        let is_string = matches!(w.view(), Value::String(_));
        if !is_string && put_scalar(&mut self.out, w) {
            return Ok(());
        }
        if let Some(i) = self.seen.get(&w.bits()) {
            self.out.push(tag::KNOWN);
            self.out.extend_from_slice(&i.to_le_bytes());
            return Ok(());
        }
        match w.view() {
            Value::String(_) => {
                self.note_drvs(w);
                put_scalar(&mut self.out, w);
            }
            Value::List(l) => {
                self.out.push(tag::LIST);
                put_len(&mut self.out, l.len as usize);
                for c in l.cells() {
                    self.value(ev, c.get())?;
                }
            }
            Value::Attrs(a) => match Drv::of(ev, w, a)? {
                Some(drv) => {
                    self.out.push(tag::DERIVATION);
                    for w in [drv.drv_path, drv.name, drv.output] {
                        self.value(ev, w)?;
                    }
                    self.out.push(u8::from(drv.specified));
                    put_len(&mut self.out, drv.outputs.len());
                    for o in &drv.outputs {
                        self.value(ev, o.name)?;
                        self.value(ev, o.path)?;
                        self.out.push(u8::from(o.specified));
                    }
                }
                None => {
                    self.out.push(tag::ATTRS);
                    put_len(&mut self.out, a.len());
                    for attr in a.iter() {
                        self.name(ev, attr.sym);
                        self.value(ev, attr.cell.get())?;
                    }
                }
            },
            _ => unreachable!("`identify` refuses a function"),
        }
        self.seen.insert(w.bits(), self.made);
        self.made += 1;
        Ok(())
    }

    /// The place of a name, and its bytes when it is new.
    fn name(&mut self, ev: &Evaluator, sym: Sym) {
        let next = self.names.len() as u32;
        let i = *self.names.entry(sym).or_insert(next);
        self.out.extend_from_slice(&i.to_le_bytes());
        if i == next {
            put_bytes(&mut self.out, ev.interner.name(sym));
        }
    }
}

/// The value of an entry. The store paths it names may be made by nobody in
/// this run, so each is noted with the `application` that makes it.
fn decode(ev: &mut Evaluator, bytes: &[u8], application: Word) -> Option<Word> {
    let mut d = Decoder {
        data: ev.arena.alloc_bytes(bytes),
        made: Vec::new(),
        names: Vec::new(),
        items: Vec::new(),
        attrs: Vec::new(),
        paths: FxHashSet::default(),
    };
    let hashes = d.hashes()?;
    let w = d.value(ev)?;
    if !d.data.is_empty() {
        return None;
    }
    let mut cache = ev.drv.hash_cache.lock().unwrap();
    for (p, h) in hashes {
        if !cache.contains_key(&p) {
            cache.insert(p, h);
        }
    }
    drop(cache);
    let mut makers = ev.calls.makers.lock();
    for p in d.paths {
        makers.entry(p).or_default().push(application);
    }
    Some(w)
}

/// Strings are slices of the entry, which is in the arena.
struct Decoder {
    data: &'static [u8],
    made: Vec<Word>,
    names: Vec<Sym>,
    /// The elements of the lists and sets that are open, innermost last.
    items: Vec<Word>,
    attrs: Vec<(Sym, Pos, Word)>,
    paths: FxHashSet<StorePath>,
}

impl Decoder {
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (a, rest) = self.data.split_first_chunk()?;
        self.data = rest;
        Some(*a)
    }

    fn u8(&mut self) -> Option<u8> {
        self.array().map(|[b]| b)
    }

    fn bool(&mut self) -> Option<bool> {
        self.u8().map(|b| b != 0)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn bytes(&mut self) -> Option<&'static [u8]> {
        let n = self.u32()? as usize;
        self.data.split_off(..n)
    }

    /// A store path, noted.
    fn path(&mut self) -> Option<&'static [u8]> {
        let p = self.bytes()?;
        self.paths.extend(store_path(split_built(p).1));
        Some(p)
    }

    fn name(&mut self, ev: &mut Evaluator) -> Option<Sym> {
        let i = self.u32()? as usize;
        if i == self.names.len() {
            let name = self.bytes()?;
            self.names.push(ev.sym(name));
        }
        self.names.get(i).copied()
    }

    fn hashes(&mut self) -> Option<Vec<(StorePath, Arc<DrvHash>)>> {
        let mut found = Vec::new();
        for _ in 0..self.u32()? {
            let p = StorePath::from_base_name(from_utf8(self.bytes()?).ok()?).ok()?;
            let kind = match self.bool()? {
                true => DrvHashKind::Deferred,
                false => DrvHashKind::Regular,
            };
            let mut hashes = BTreeMap::new();
            for _ in 0..self.u32()? {
                let output = from_utf8(self.bytes()?).ok()?.to_owned();
                let hash = Hash::from_bytes(HashAlgo::Sha256, &self.array::<32>()?).ok()?;
                hashes.insert(output, hash);
            }
            found.push((p, Arc::new(DrvHash::new(hashes, kind))));
        }
        Some(found)
    }

    fn value(&mut self, ev: &mut Evaluator) -> Option<Word> {
        let w = match self.u8()? {
            tag::NULL => return Some(Word::NULL),
            tag::FALSE => return Some(Word::FALSE),
            tag::TRUE => return Some(Word::TRUE),
            tag::INT => return Some(ev.mk_int(i64::from_le_bytes(self.array()?))),
            tag::FLOAT => {
                let bits = u64::from_le_bytes(self.array()?);
                return Some(ev.mk_float(f64::from_bits(bits)));
            }
            tag::STRING => self.string(ev)?,
            tag::STORE_PATH => {
                let p = self.path()?;
                let ctx = ev.arena.alloc_slice(&[Ctx::Opaque(p)]);
                ev.arena.mk_string_static(p, ctx)
            }
            tag::INPUT => {
                let p = self.path()?;
                return Some(ev.arena.mk_path(p, Seal::Input));
            }
            tag::PATH => {
                let p = self.path()?;
                return Some(ev.arena.mk_path(p, Seal::Sealed));
            }
            tag::KNOWN => {
                let i = self.u32()? as usize;
                return self.made.get(i).copied();
            }
            tag::LIST => {
                let start = self.items.len();
                for _ in 0..self.u32()? {
                    let w = self.value(ev)?;
                    self.items.push(w);
                }
                let w = ev.mk_list(&self.items[start..]);
                self.items.truncate(start);
                w
            }
            tag::ATTRS => {
                let start = self.attrs.len();
                for _ in 0..self.u32()? {
                    let sym = self.name(ev)?;
                    let w = self.value(ev)?;
                    self.attrs.push((sym, Pos::NONE, w));
                }
                let w = ev.mk_attrs(&mut self.attrs[start..], Pos::NONE).ok()?;
                self.attrs.truncate(start);
                w
            }
            tag::DERIVATION => {
                let [drv_path, name, output] = [self.value(ev)?, self.value(ev)?, self.value(ev)?];
                let specified = self.bool()?;
                let mut outputs = Vec::new();
                for _ in 0..self.u32()? {
                    outputs.push(Output {
                        name: self.value(ev)?,
                        path: self.value(ev)?,
                        specified: self.bool()?,
                    });
                }
                let drv = Drv {
                    drv_path,
                    name,
                    output,
                    specified,
                    outputs,
                };
                drv.value(ev).ok()?
            }
            _ => return None,
        };
        self.made.push(w);
        Some(w)
    }

    fn string(&mut self, ev: &mut Evaluator) -> Option<Word> {
        let bytes = self.bytes()?;
        let mut ctx = Vec::new();
        for _ in 0..self.u32()? {
            ctx.push(match self.u8()? {
                tag::OPAQUE => Ctx::Opaque(self.path()?),
                tag::DRV_DEEP => Ctx::DrvDeep(self.path()?),
                tag::BUILT => Ctx::Built {
                    drv: self.path()?,
                    output: self.bytes()?,
                },
                _ => return None,
            });
        }
        let ctx = ev.arena.intern_ctx(&ctx);
        Some(ev.arena.mk_string_static(bytes, ctx))
    }
}

fn store_path(bytes: &[u8]) -> Option<StorePath> {
    match paths::to_store_path(bytes) {
        Some((Ok(sp), _)) => Some(sp),
        _ => None,
    }
}

/// Runs the call that makes the store path of `path`, when a result from
/// disk named it and nothing else in this run or in the store has it.
pub(crate) fn make_path(ev: &mut Evaluator, path: &[u8]) -> EvalResult<()> {
    if ev.calls.makers.is_empty() {
        return Ok(());
    }
    match store_path(path) {
        Some(sp) => make(ev, &sp),
        None => Ok(()),
    }
}

pub(crate) fn make(ev: &mut Evaluator, p: &StorePath) -> EvalResult<()> {
    let mut next = 0;
    // a call can find its own calls on disk, which are then makers too
    while let Some(makers) = ev.calls.makers.get(p)
        && let Some(application) = makers.get(next)
        && !ev.drv.drvs.lock().contains_key(p)
        && ev.known.get(p).is_none()
    {
        if p.on_disk().exists() {
            ev.known.add_on_disk(p.clone());
            return Ok(());
        }
        evaluate(ev, *application)?;
        next += 1;
    }
    Ok(())
}

/// `make` for `root` and all it refers to: what a build uploads.
pub(crate) fn make_closure(ev: &mut Evaluator, root: &StorePath) -> EvalResult<()> {
    if ev.calls.makers.is_empty() {
        return Ok(());
    }
    let mut todo = vec![root.clone()];
    let mut seen = FxHashSet::default();
    while let Some(p) = todo.pop() {
        if !seen.insert(p.clone()) {
            continue;
        }
        make(ev, &p)?;
        todo.extend(ev.drv.references(&p).into_iter().flatten());
        if let Some(o) = ev.known.origin(&p)
            && let Some(refs) = o.text_refs()
        {
            todo.extend(refs.iter().cloned());
        }
    }
    Ok(())
}
