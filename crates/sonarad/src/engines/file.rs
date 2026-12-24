//! `engines.json`: reading, migrating and saving the file.
use super::*;

/// The text of `engines.json` (`None` when it is missing), or why it cannot
/// be read (locked, or not UTF-8): never taken for a missing file.
pub(super) fn read_text(file: &Path) -> Result<Option<String>, String> {
    let why = |e: &dyn std::fmt::Display| format!("cannot read {FILE} ({e})");
    match crate::config::read_bytes(file) {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|e| why(&e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(why(&e)),
    }
}

/// The `engines` array of `engines.json` (none when the file is missing)
/// and whether the file is of an older format (to migrate), or why the
/// file cannot be read: not JSON, not an object, or `engines` is not a list
/// (an object without `engines` has none).
pub(super) fn parse_file(text: Option<&str>) -> Result<(Vec<Value>, bool), String> {
    let Some(text) = text else {
        return Ok((Vec::new(), false));
    };
    // Windows PowerShell 5 writes a byte order mark, as config.json allows.
    let v = match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return Err(format!("{FILE} is not an object with 'engines'")),
        Err(e) => return Err(format!("{FILE} is not valid JSON ({e})")),
    };
    let raws = match v.get("engines") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(format!("'engines' in {FILE} is not a list")),
    };
    let legacy = v.get("format").and_then(Value::as_u64).unwrap_or(1) < FORMAT;
    Ok((raws, legacy))
}

/// Bind what a format 1 file left unbound to the entry's origin now (the
/// file is local, so its addresses are the user's): Credential Manager keys
/// without an origin, and `env:` entries without `key_origin`. Problems are
/// for the log; a key that cannot be bound stays unbound and is not sent.
pub(super) fn migrate(store: &dyn KeyStore, raws: &mut [Value], problems: &mut Vec<String>) {
    for raw in raws.iter_mut() {
        let Some(id) = raw.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let origin = origin_of(raw);
        let env = raw
            .get("key_ref")
            .and_then(Value::as_str)
            .is_some_and(|k| k.starts_with("env:"));
        if let (true, Some(o), Some(m)) = (env, &origin, raw.as_object_mut()) {
            m.entry(KEY_ORIGIN).or_insert_with(|| json!(o));
        }
        if let Ok(Some(k)) = store.get(&id) {
            if k.origin.is_none() {
                let done = match &origin {
                    Some(o) => store.set(&id, &k.secret, o).map_err(|e| e.to_string()),
                    None => Err("the engine has no address".into()),
                };
                if let Err(e) = done {
                    problems.push(format!(
                        "engine '{id}': its key could not be bound to an address ({e}); \
                         enter it again"
                    ));
                }
            }
        }
    }
}

/// The refusal of a change while the file cannot be taken in.
fn refused(why: String) -> Failure {
    bad(format!("{why}; nothing changed"))
}

impl Engines {
    /// The entries of the file's profiles. An entry of `old` whose stored
    /// profile is the same is kept as it is (the same engine). An entry
    /// over the limit or without a unique id goes to `skipped`, which every
    /// save writes back.
    pub(super) fn entries_from(
        &self,
        raws: Vec<Value>,
        mut old: Vec<Entry>,
        problems: &mut Vec<String>,
    ) -> Vec<Entry> {
        let mut entries = Vec::new();
        let mut skipped = Vec::new();
        for raw in raws {
            let id = raw
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if id.is_empty() || entries.iter().any(|e: &Entry| e.id == id) {
                problems.push(format!(
                    "{FILE}: an entry without a unique id was skipped (kept in the file)"
                ));
                skipped.push(raw);
                continue;
            }
            if entries.len() >= MAX_PROFILES {
                problems.push(format!(
                    "{FILE}: engine '{id}' is not used: at most {MAX_PROFILES} engines (kept in \
                     the file)"
                ));
                skipped.push(raw);
                continue;
            }
            if let Some(i) = old.iter().position(|e| e.id == id && e.raw == raw) {
                let kept = old.swap_remove(i);
                if let State::Invalid(m) = &kept.state {
                    problems.push(format!("{FILE}: engine '{id}' is not used: {m}"));
                }
                entries.push(kept);
                continue;
            }
            let state = match self.build(&raw) {
                Ok(e) => State::Ready(e),
                Err(ProfileError::Unsupported { kind, .. }) => {
                    problems.push(format!(
                        "{FILE}: engine '{id}' of kind '{kind}' is not supported by this \
                         version; kept, not used"
                    ));
                    State::Unsupported
                }
                Err(ProfileError::Invalid(m)) => {
                    problems.push(format!("{FILE}: engine '{id}' is not used: {m}"));
                    State::Invalid(m)
                }
            };
            entries.push(Entry { id, raw, state });
        }
        *self.skipped() = skipped;
        entries
    }

    /// `engine_reload`: read `engines.json` again, the only way a `command`
    /// profile reaches a running runtime. It takes nothing from the
    /// request. An unchanged profile keeps its engine; a changed one is
    /// replaced in the registries, a gone or unusable one unregistered.
    /// A file that cannot be read or is not JSON changes nothing.
    pub fn reload(&self) -> Result<Reloaded, Failure> {
        let mut out = Reloaded::default();
        let mut entries = self.lock();
        let text = read_text(&self.file).map_err(refused)?;
        let (raws, _) = parse_file(text.as_deref()).map_err(refused)?;
        // An edit of the file is an edit path too (spec 6.4): a key whose
        // origin is no longer its entry's is deleted. A reload never binds
        // a key (only the migration at start does).
        // Only the first entry of an id is used, so only its address counts.
        let mut ids = HashSet::new();
        for raw in &raws {
            if ids.insert(raw.get("id").and_then(Value::as_str)) {
                self.drop_key_bound_elsewhere(raw);
            }
        }
        *self.seen() = text;
        let old: Vec<Entry> = entries.drain(..).collect();
        let before: Vec<(String, Arc<External>)> = old
            .iter()
            .filter_map(|e| match &e.state {
                State::Ready(x) => Some((e.id.clone(), x.clone())),
                _ => None,
            })
            .collect();
        let next = self.entries_from(raws, old, &mut out.problems);
        *entries = next;
        let now: Vec<(String, Arc<External>)> = entries
            .iter()
            .filter_map(|e| match &e.state {
                State::Ready(x) => Some((e.id.clone(), x.clone())),
                _ => None,
            })
            .collect();
        drop(entries);
        let registries = self.registries();
        for (id, x) in &before {
            match now.iter().find(|(i, _)| i == id) {
                Some((_, y)) if Arc::ptr_eq(x, y) => {}
                Some((_, y)) => {
                    x.cancel();
                    for r in &registries {
                        let _ = r.replace(y.clone());
                    }
                    out.changed.push(id.clone());
                }
                None => {
                    x.cancel();
                    for r in &registries {
                        let _ = r.unregister(id);
                    }
                    out.changed.push(id.clone());
                }
            }
        }
        for (id, y) in &now {
            if !before.iter().any(|(i, _)| i == id) {
                for r in &registries {
                    if let Err(e) = r.register(y.clone()) {
                        self.note(&format!("engine {id}: not registered: {e}"));
                    }
                }
            }
        }
        for p in &out.problems {
            self.note(p);
        }
        self.note(&format!(
            "engine reload engines={} changed={}",
            self.lock().len(),
            out.changed.len()
        ));
        Ok(out)
    }

    pub(super) fn seen(&self) -> MutexGuard<'_, Option<String>> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn skipped(&self) -> MutexGuard<'_, Vec<Value>> {
        self.skipped.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether a change can be saved now: a file that cannot be read or is
    /// not JSON refuses it (`take_in_file_changes`). It changes nothing, so
    /// a caller can ask before it acts on the change.
    pub fn check_file(&self) -> Result<(), Failure> {
        let text = read_text(&self.file).map_err(refused)?;
        if *self.seen() != text {
            parse_file(text.as_deref()).map_err(refused)?;
        }
        Ok(())
    }

    /// Before a save: take in what was written to the file since it was
    /// last read or saved (a lost update otherwise). A file that cannot be
    /// read or is not JSON is refused, never overwritten.
    pub(super) fn take_in_file_changes(&self) -> Result<(), Failure> {
        let text = read_text(&self.file).map_err(refused)?;
        let changed = *self.seen() != text;
        if changed {
            self.note(&format!(
                "{FILE} changed on disk; read again before the save"
            ));
            self.reload()?;
        }
        Ok(())
    }

    /// Write `entries`, then the `skipped` ones as they were.
    pub(super) fn save(&self, entries: &[Entry], skipped: &[Value]) -> Result<(), Failure> {
        let raws: Vec<&Value> = entries.iter().map(|e| &e.raw).chain(skipped).collect();
        let v = json!({"format": FORMAT, "engines": raws});
        crate::config::write_json(&self.file, &v)
            .map_err(|e| Failure::new(Code::Engine, format!("cannot save {FILE}: {e}")))?;
        // Unreadable right after the write: read again before the next save.
        *self.seen() = read_text(&self.file).ok().flatten();
        Ok(())
    }
}
