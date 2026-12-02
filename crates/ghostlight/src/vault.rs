//! A vault is imported once into an immutable, content-addressed snapshot, and
//! the world's `EvidenceSource` seam reads only snapshots.
//!
//! `VaultSnapshot::build` is the only reader of a vault directory. It admits
//! the notes a `VaultProfile` names, hashes their bytes, parses titles, aliases
//! and wikilinks, and derives the snapshot id from the profile and those bytes
//! alone: no clock, no model, no host path. Retrieval then runs against the
//! snapshot, so a live edit to the vault cannot change what a seed or an
//! elaborator is shown until the vault is imported again, and an import of
//! unchanged bytes is a no-op.
//!
//! Evidence is bounded excerpts: output is `EvidenceReceipt`s whose `excerpt`
//! and `source` are prompt material and whose `reference` is the only thing that
//! can ever reach the journal. Nothing here writes to a vault, touches git or
//! the network, or holds world truth.

use super::EvidenceRef;
use super::elaboration::{EvidenceError, EvidenceQuery, EvidenceReceipt, EvidenceSource};
use async_trait::async_trait;
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

/// Below `MAX_PATCH_EVIDENCE` (64), so a session that cites everything it was
/// handed still fits inside one patch.
const MAX_VAULT_RECEIPTS: usize = 24;
const MAX_HITS_PER_REFERENT: usize = 3;
/// One hop, never recursive: a note's neighbours are context, and a transitive
/// walk would hand a session the whole vault under one referent.
const MAX_LINK_FANOUT: usize = 4;
const MAX_EXCERPT_CHARS: usize = 800;
const MAX_VAULT_NOTES: usize = 4_096;
const MAX_NOTE_BYTES: u64 = 512 * 1024;

/// CultCache schema ids of the two persistent kinds.
pub const VAULT_PROFILE_SCHEMA: &str = "ghostlight.vault_profile.v1";
pub const VAULT_SNAPSHOT_SCHEMA: &str = "ghostlight.vault_snapshot.v1";
/// Domain tag of the id digest. Changing how the id is derived changes this.
const ID_DOMAIN: &[u8] = b"ghostlight.vault_snapshot.v1\0";
/// A snapshot is a fact about bytes, not an event, so its row carries a fixed
/// store time rather than a clock read.
const SNAPSHOT_STORED_AT: &str = "1970-01-01T00:00:00+00:00";

/// No variant carries an absolute filesystem path: `seed_once` maps this error
/// straight into the owner's command receipt, and the reference format this
/// module hands back is deliberately vault-relative, so the error text must be
/// too. `Scope` carries only the vault-relative string the caller supplied.
#[derive(Debug, Error)]
pub enum VaultError {
    #[error("vault root is not a readable directory")]
    Root,
    #[error("vault scope escapes its root: {0}")]
    Scope(String),
    #[error("vault pattern is not a vault-relative path written with forward slashes: {0}")]
    Pattern(String),
    #[error("vault holds more than {MAX_VAULT_NOTES} notes")]
    TooManyNotes,
    #[error("the snapshot store could not be written or read")]
    Store,
    #[error("no snapshot with that id is in the store")]
    NotImported,
    #[error("the stored snapshot is not a canonical snapshot of its own id")]
    Corrupt,
}

/// What to import from one vault. Any Obsidian-style folder of `.md` files plugs
/// in through a profile. `.obsidian`, `.git` and every other dot-directory are
/// always skipped, and so is a nested vault (a subdirectory holding its own
/// `.obsidian`) unless `include` names it or something inside it. Repository
/// machinery is never lore: a file named `AGENTS.md`, `CLAUDE.md` or `README.md`
/// (any case, any depth) is always skipped.
///
/// Production profiles are `PRODUCTION_VAULTS` below; a profile is data and
/// nothing else owns one.
///
/// `root` is machine-local: it locates the files and is deliberately not part of
/// the snapshot id nor carried into the snapshot, so one vault imported on two
/// hosts is one snapshot.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VaultProfile {
    pub name: String,
    pub root: PathBuf,
    /// Vault-relative directories to admit notes from, no wildcards; empty
    /// admits everything under `scope` that is not excluded.
    pub include: Vec<String>,
    /// Vault-relative paths of directories or files not admitted, written with
    /// forward slashes: `Spoilers.md`, `Game Design`, `Stories/*/Branch Map.md`.
    /// A `*` stands for any run of characters inside one path component, never
    /// across a `/`. A pattern also excludes everything under a directory it
    /// names. A backslash is refused at build rather than matching nothing.
    pub exclude: Vec<String>,
    /// A vault-relative subdirectory the import is narrowed to; empty is the
    /// whole root. References stay relative to `root`.
    pub scope: String,
}

/// A vault production serves: its name, its root under the host's vault base,
/// and what is never lore. The one place a production profile is written; the
/// base directory is the host's own, so the same table builds on a workstation
/// and on a server.
struct ProductionVault {
    name: &'static str,
    root: &'static str,
    exclude: &'static [&'static str],
    /// The periods of its lore a world may be set in, and which one a Begin
    /// that names none gets. Not part of the profile, so a snapshot id does
    /// not depend on it.
    eras: &'static [VaultEra],
    default_era: &'static str,
}

/// One period of a vault's lore. `withhold` lists vault-relative paths whose
/// notes are not evidence for a world set in this era.
#[derive(Debug)]
pub struct VaultEra {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub withhold: &'static [&'static str],
}

const fn era(id: &'static str, label: &'static str, description: &'static str) -> VaultEra {
    VaultEra { id, label, description, withhold: &[] }
}

const PRODUCTION_VAULTS: [ProductionVault; 4] = [
    ProductionVault {
        name: "aetheria",
        root: "AetheriaLore/Aetheria",
        exclude: &[
            "Brainstorming",
            "Game Design",
            "Spoilers.md",
            "static",
            "Stories/How Branching Stories Are Made.md",
            "Stories/*/Coordinator Strategy.md",
            "Stories/*/Branch Map.md",
        ],
        // The vault splits its own lore by folder. Pre-Elysium is the default
        // (question aetheria-pre-elysium-pin: late Sol); the pin is this one
        // string.
        default_era: "pre-elysium",
        eras: &[
            VaultEra {
                id: "pre-elysium",
                label: "Pre-Elysium",
                description: "Late Sol, the Existential Collapse (2750-3025): aging infrastructure and institutions fail, wireheading is an industry, uploaded and uplifted minds hold unequal standing, powers fight over who survives; no FTL, no Elysium, no aether.",
                withhold: &["Worldbuilding/Post-Elysium"],
            },
            era(
                "post-elysium",
                "Post-Elysium",
                "After the Rupture: Sol's civilization displaced into Elysium, a sealed hostile domain; aether, espers, pseudospace, necrotech and spirits exist; old political habits survive with sharper tools.",
            ),
        ],
    },
    // Eusocial Interbeing is the Zyphos setting (ruling vault-profile-zyphos);
    // the Zyphos repository around it is machinery.
    ProductionVault {
        name: "zyphos",
        root: "Zyphos/Eusocial Interbeing",
        exclude: &["Game Design", "Inspirations"],
        // The vault states no timeline: one present-day era.
        default_era: "imperial-present",
        eras: &[era(
            "imperial-present",
            "The Airawa Empire",
            "The Airawa Empire rules a quarter of a continent through the Biological Memetic Engine; native nations resist; the Sa'ueia are nomads on another continent.",
        )],
    },
    ProductionVault {
        name: "delvehold",
        root: "Delvehold/Delvehold",
        exclude: &["Game Design", "Documentation"],
        // The vault states no timeline: one present-day era.
        default_era: "present",
        eras: &[era(
            "present",
            "The Greathold now",
            "The Greathold now: dwarven Holds in the Vaults of a mountain-range dungeon, at the start of a magical industrial revolution; delvers work dungeon contracts.",
        )],
    },
    ProductionVault {
        name: "avatar",
        root: "Avatar",
        exclude: &[],
        // Humanity's waves are the spine. The vault does not partition notes
        // by era, so no era withholds a path.
        default_era: "rda-return",
        eras: &[
            era(
                "contact",
                "Contact (2130s-2140s)",
                "The first wave: RDA mining, the Avatar Program, TAP, and the contact disease.",
            ),
            era(
                "first-war",
                "The First War (2154)",
                "Hometree falls, Toruk Makto unites the clans, and the RDA is expelled from Pandora.",
            ),
            era(
                "aftermath",
                "Aftermath (2154-2168)",
                "No RDA on Pandora; defectors live at Hell's Gate and Jake prepares for the return.",
            ),
            era(
                "rda-return",
                "The RDA returns (2168-2169)",
                "The second wave: the colonization mandate, the Bridgehead, and Ardmore.",
            ),
            era(
                "western-frontier-war",
                "Western Frontier War (2169)",
                "The western frontier war of 2169, in the second wave's colonization.",
            ),
            era(
                "reef-war",
                "The Reef War (2169-2170)",
                "The Metkayina reef clan, tulkun hunting, and the amrita the hunters want.",
            ),
            era(
                "fire-and-ash",
                "Fire and Ash (2170 on)",
                "Mangkwan, Varang, and a Na'vi-on-Na'vi war.",
            ),
        ],
    },
];

/// The eras `name` offers and the default among them, or `None` for a name
/// production does not serve.
pub fn production_eras(name: &str) -> Option<(&'static [VaultEra], &'static str)> {
    let vault = PRODUCTION_VAULTS.iter().find(|vault| vault.name == name)?;
    Some((vault.eras, vault.default_era))
}

/// The names of the vaults production serves.
pub fn production_vault_names() -> impl Iterator<Item = &'static str> {
    PRODUCTION_VAULTS.iter().map(|vault| vault.name)
}

/// The production profile of `name`, rooted under `base`, or `None` for a name
/// production does not serve.
pub fn production_profile(name: &str, base: &Path) -> Option<VaultProfile> {
    let vault = PRODUCTION_VAULTS.iter().find(|vault| vault.name == name)?;
    Some(VaultProfile {
        name: vault.name.into(),
        root: base.join(vault.root),
        exclude: vault.exclude.iter().map(|text| (*text).to_owned()).collect(),
        ..VaultProfile::default()
    })
}

/// The sha256, as lowercase hex, of the canonical encoding of the profile and
/// the sorted `(path, sha256)` pairs of its admitted notes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
pub struct SnapshotId(String);

impl SnapshotId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The id a stored name spells: sixty-four lowercase hex digits, nothing
    /// that could name another path.
    pub fn parse(text: &str) -> Result<Self, VaultError> {
        if text.len() == 64 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(Self(text.to_owned()))
        } else {
            Err(VaultError::Corrupt)
        }
    }
}

impl std::fmt::Display for SnapshotId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported(SnapshotId),
    /// The store already holds this id; nothing was written.
    AlreadyImported(SnapshotId),
}

/// One note as the snapshot holds it. The body is kept because the corpora this
/// reads are a few megabytes of markdown and retrieval must not return to the
/// directory.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SnapshotNote {
    /// The evidence reference: the note's NFC vault-relative path with forward
    /// slashes, e.g. `Spoilers/Places/Low Sere.md`. It is a path and not a
    /// wikilink target, because stems collide across directories; not a scheme,
    /// because the kernel has no scheme registry; and not a digest, because a
    /// human must be able to resolve it years later.
    reference: String,
    /// Of the file's text with CRLF folded to LF, lowercase hex.
    sha256: String,
    /// Frontmatter title, else the filename stem.
    title: String,
    aliases: Vec<String>,
    /// Wikilink targets, left side only.
    links: Vec<String>,
    /// Everything after the frontmatter block. HTML blocks stay as text.
    body: String,
}

/// An immutable import of one vault. It holds no path to the vault.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VaultSnapshot {
    id: SnapshotId,
    /// The canonical profile with `root` emptied.
    profile: VaultProfile,
    notes: Vec<SnapshotNote>,
}

impl VaultSnapshot {
    pub fn id(&self) -> &SnapshotId {
        &self.id
    }

    pub fn profile(&self) -> &VaultProfile {
        &self.profile
    }

    pub fn note_count(&self) -> usize {
        self.notes.len()
    }

    /// The canonical bytes of the snapshot: the same vault gives the same bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        rmp_serde::to_vec_named(self).expect("a snapshot is plain data")
    }

    /// The only reader of a vault directory. `scope` and every walk step are
    /// bounded: each directory and note is canonicalized and admitted only when
    /// its canonical form still starts with the vault's canonical root, and a
    /// directory entry that is itself a reparse point is refused outright
    /// rather than descended into, because canonicalizing its *contents* would
    /// still resolve through it before the containment check ever ran.
    ///
    /// Known limit: a hard link inside the root to a file outside it is an
    /// ordinary file with its own name and is admitted. A link count above one
    /// does not say where the other names live, so no cheap check exists; the
    /// vaults are operator-owned copies and a profile's root must be trusted.
    pub fn build(profile: &VaultProfile) -> Result<Self, VaultError> {
        let root = profile.root.canonicalize().map_err(|_| VaultError::Root)?;
        if !root.is_dir() {
            return Err(VaultError::Root);
        }
        let scope = relative_dir(&profile.scope).ok_or_else(|| VaultError::Scope(profile.scope.clone()))?;
        let canonical = VaultProfile {
            name: profile.name.clone(),
            root: PathBuf::new(),
            include: canonical_dirs(&profile.include, false)?,
            exclude: canonical_dirs(&profile.exclude, true)?,
            scope: scope.clone(),
        };
        let start = if scope.is_empty() {
            root.clone()
        } else {
            root.join(&scope)
                .canonicalize()
                .map_err(|_| VaultError::Scope(scope.clone()))?
        };
        if !start.starts_with(&root) || !start.is_dir() {
            return Err(VaultError::Scope(scope));
        }

        let mut found = Vec::new();
        collect_notes(&root, &start, &scope, &canonical, &mut found)?;
        found.sort();

        let mut notes: BTreeMap<String, SnapshotNote> = BTreeMap::new();
        for (reference, path) in found {
            if notes.contains_key(&reference) {
                continue;
            }
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            if metadata.len() > MAX_NOTE_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            // A checkout with autocrlf holds the same note: fold before the
            // hash, the parse and the stored body.
            let text = text.replace("\r\n", "\n");
            let stem = Path::new(&reference)
                .file_stem()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (front, body) = split_frontmatter(&text);
            let (front_title, aliases) = read_front_keys(front);
            notes.insert(
                reference.clone(),
                SnapshotNote {
                    reference,
                    sha256: hex(&Sha256::digest(text.as_bytes())),
                    title: front_title.unwrap_or(stem),
                    aliases,
                    links: wikilink_targets(body),
                    body: body.to_owned(),
                },
            );
        }
        let notes: Vec<SnapshotNote> = notes.into_values().collect();
        Ok(Self {
            id: snapshot_id(&canonical, &notes),
            profile: canonical,
            notes,
        })
    }

    /// Writes this snapshot as `<id>.cc` under `directory`. A directory entry
    /// that already loads as this snapshot is left untouched; one that does not
    /// (zero bytes, foreign, torn) is replaced. The file appears whole or not at
    /// all: it is written under a name no other importer shares and renamed into
    /// place, and a rename that loses to a concurrent importer of the same id is
    /// success, because the winner holds the same bytes. The store's lock
    /// sidecar is removed, so an import leaves exactly one file.
    pub fn import_into(&self, directory: &Path) -> Result<ImportOutcome, VaultError> {
        let already = || Self::load(directory, &self.id).is_ok_and(|held| held == *self);
        if already() {
            return Ok(ImportOutcome::AlreadyImported(self.id.clone()));
        }
        std::fs::create_dir_all(directory).map_err(|_| VaultError::Store)?;
        let path = directory.join(format!("{}.cc", self.id));
        let partial = directory.join(format!("{}.cc.{}.partial", self.id, unique_suffix()));
        let written = self.write_store(&partial);
        let _ = std::fs::remove_file(sidecar(&partial));
        let published = written.and_then(|()| {
            // Unix replaces a held file atomically. Windows refuses to, so a
            // corrupt predecessor is removed and the rename tried once more.
            std::fs::rename(&partial, &path)
                .or_else(|_| {
                    if already() {
                        return Ok(());
                    }
                    let _ = std::fs::remove_file(&path);
                    std::fs::rename(&partial, &path)
                })
                .map_err(|_| VaultError::Store)
        });
        let _ = std::fs::remove_file(&partial);
        match published {
            Ok(()) => Ok(ImportOutcome::Imported(self.id.clone())),
            Err(_) if already() => Ok(ImportOutcome::AlreadyImported(self.id.clone())),
            Err(error) => Err(error),
        }
    }

    fn write_store(&self, partial: &Path) -> Result<(), VaultError> {
        let mut store = OwnedRedbMessagePackBackingStore::new(partial).map_err(|_| VaultError::Store)?;
        store
            .push(&CultCacheEnvelope {
                key: self.id.to_string(),
                r#type: VAULT_SNAPSHOT_SCHEMA.into(),
                payload: self.to_bytes(),
                stored_at: SNAPSHOT_STORED_AT.into(),
                schema_id: Some(VAULT_SNAPSHOT_SCHEMA.into()),
            })
            .map_err(|_| VaultError::Store)
    }

    /// Reads the stored snapshot of `id`. The id is the stored row's own key and
    /// field, read back and compared, never re-derived: the note bytes it was
    /// derived from are not kept.
    ///
    /// The store opens a file read-write, creates a lock sidecar beside it and
    /// writes a table on open, so the stored file is never opened: a private
    /// copy in the system temp directory is, and removed after. Loading leaves
    /// the store directory as it was, works on a read-only one, and takes no
    /// lock that a concurrent loader or importer could collide with.
    pub fn load(directory: &Path, id: &SnapshotId) -> Result<Self, VaultError> {
        let path = directory.join(format!("{id}.cc"));
        if !path.is_file() {
            return Err(VaultError::NotImported);
        }
        let scratch = std::env::temp_dir().join(format!("ghostlight-vault-load-{}", unique_suffix()));
        let copied = std::fs::create_dir_all(&scratch)
            .and_then(|()| std::fs::copy(&path, scratch.join("snapshot.cc")))
            .map_err(|_| VaultError::Store);
        let read = copied.and_then(|_| Self::read_row(&scratch.join("snapshot.cc"), id));
        let _ = std::fs::remove_dir_all(&scratch);
        read
    }

    /// Records this snapshot as the one `profile`'s last import produced: the
    /// file `<profile>.current` in the store holds its id. The server reads
    /// this pointer and never a vault directory; only an importer writes it.
    pub fn record_current(&self, directory: &Path) -> Result<(), VaultError> {
        let path = current_path(directory, &self.profile.name)?;
        let partial = directory.join(format!("{}.current.{}.partial", self.profile.name, unique_suffix()));
        let written = std::fs::write(&partial, self.id.as_str())
            .and_then(|()| std::fs::rename(&partial, &path).or_else(|_| {
                let _ = std::fs::remove_file(&path);
                std::fs::rename(&partial, &path)
            }))
            .map_err(|_| VaultError::Store);
        let _ = std::fs::remove_file(&partial);
        written
    }

    /// The id the last import of `profile` recorded in `directory`.
    pub fn current_id(directory: &Path, profile: &str) -> Result<SnapshotId, VaultError> {
        let text = std::fs::read_to_string(current_path(directory, profile)?)
            .map_err(|_| VaultError::NotImported)?;
        SnapshotId::parse(text.trim())
    }

    /// A deterministic premise for a seed given no brief: the first
    /// `MAX_EXCERPT_CHARS` of the vault's entry note. The entry note is the
    /// shallowest `index` note, else the shallowest note named for the
    /// vault's scope or title, else the first note by path; a vault of no
    /// notes has none.
    pub fn premise(&self) -> Option<String> {
        let depth = |note: &&SnapshotNote| note.reference.matches('/').count();
        let stem = |note: &SnapshotNote| {
            Path::new(&note.reference)
                .file_stem()
                .map(|value| value.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        };
        let entry = self
            .notes
            .iter()
            .filter(|note| stem(note) == "index")
            .min_by_key(|note| depth(note))
            .or_else(|| self.notes.iter().min_by_key(|note| depth(note)))?;
        let text: String = entry.body.trim().chars().take(MAX_EXCERPT_CHARS).collect();
        (!text.is_empty()).then_some(text)
    }

    fn read_row(copy: &Path, id: &SnapshotId) -> Result<Self, VaultError> {
        let store = OwnedRedbMessagePackBackingStore::new(copy).map_err(|_| VaultError::Corrupt)?;
        let rows = store.pull_all().map_err(|_| VaultError::Corrupt)?;
        let [row] = rows.as_slice() else {
            return Err(VaultError::Corrupt);
        };
        if row.r#type != VAULT_SNAPSHOT_SCHEMA
            || row.schema_id.as_deref() != Some(VAULT_SNAPSHOT_SCHEMA)
            || row.key != id.as_str()
        {
            return Err(VaultError::Corrupt);
        }
        let snapshot: Self = rmp_serde::from_slice(&row.payload).map_err(|_| VaultError::Corrupt)?;
        if snapshot.id != *id || snapshot.to_bytes() != row.payload {
            return Err(VaultError::Corrupt);
        }
        Ok(snapshot)
    }
}

/// Unique across processes and threads: no two importers or loaders share a
/// temporary name.
fn unique_suffix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// The lock file the store leaves beside the file it opened.
/// `<profile>.current` in a store directory. A profile name is lowercase
/// ASCII letters, digits and hyphens: it is a file name and never a path.
fn current_path(directory: &Path, profile: &str) -> Result<PathBuf, VaultError> {
    if profile.is_empty()
        || !profile.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(VaultError::NotImported);
    }
    Ok(directory.join(format!("{profile}.current")))
}

fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Length-prefixed fields, so no two profiles or note lists share an encoding.
fn snapshot_id(profile: &VaultProfile, notes: &[SnapshotNote]) -> SnapshotId {
    fn field(digest: &mut Sha256, text: &str) {
        digest.update((text.len() as u64).to_be_bytes());
        digest.update(text.as_bytes());
    }
    fn list(digest: &mut Sha256, items: &[String]) {
        digest.update((items.len() as u64).to_be_bytes());
        for item in items {
            field(digest, item);
        }
    }
    let mut digest = Sha256::new();
    digest.update(ID_DOMAIN);
    field(&mut digest, &profile.name);
    field(&mut digest, &profile.scope);
    list(&mut digest, &profile.include);
    list(&mut digest, &profile.exclude);
    digest.update((notes.len() as u64).to_be_bytes());
    for note in notes {
        field(&mut digest, &note.reference);
        field(&mut digest, &note.sha256);
    }
    SnapshotId(hex(&digest.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// `text` as an NFC, forward-slashed, vault-relative directory path, or `None`
/// when it is absolute or holds anything but plain components.
fn relative_dir(text: &str) -> Option<String> {
    let path = Path::new(text.trim());
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return None;
    }
    Some(
        path.components()
            .map(|part| part.as_os_str().to_string_lossy().nfc().collect::<String>())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn canonical_dirs(dirs: &[String], wildcards: bool) -> Result<Vec<String>, VaultError> {
    let mut clean = BTreeSet::new();
    for dir in dirs {
        if dir.contains('\\') || (!wildcards && dir.contains('*')) {
            return Err(VaultError::Pattern(dir.clone()));
        }
        match relative_dir(dir) {
            Some(text) if !text.is_empty() => clean.insert(text),
            _ => return Err(VaultError::Scope(dir.clone())),
        };
    }
    Ok(clean.into_iter().collect())
}

/// Component-wise: `a/b` is under `a` and under itself, `ab` is not under `a`.
fn is_under(path: &str, dir: &str) -> bool {
    path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `path` or one of its ancestors matches `pattern`, component-wise.
fn matches_pattern(path: &str, pattern: &str) -> bool {
    fn glob(pattern: &[char], text: &[char]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some(('*', rest)) => (0..=text.len()).any(|taken| glob(rest, &text[taken..])),
            Some((head, rest)) => text.first() == Some(head) && glob(rest, &text[1..]),
        }
    }
    let parts: Vec<&str> = path.split('/').collect();
    let wanted: Vec<&str> = pattern.split('/').collect();
    wanted.len() <= parts.len()
        && wanted.iter().zip(&parts).all(|(want, part)| {
            glob(&want.chars().collect::<Vec<_>>(), &part.chars().collect::<Vec<_>>())
        })
}

/// Repository and agent files are never lore, in any vault, at any depth.
fn is_machinery(name: &str) -> bool {
    ["AGENTS.md", "CLAUDE.md", "README.md"]
        .iter()
        .any(|machine| name.eq_ignore_ascii_case(machine))
}

/// `(reference, path)` of every admitted note below `directory`; `relative` is
/// `directory`'s own vault-relative path. Entry order is the filesystem's and
/// carries no meaning: the caller sorts.
fn collect_notes(
    root: &Path,
    directory: &Path,
    relative: &str,
    profile: &VaultProfile,
    into: &mut Vec<(String, PathBuf)>,
) -> Result<(), VaultError> {
    let entries = std::fs::read_dir(directory).map_err(|_| VaultError::Root)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_reparse_point(&metadata) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().nfc().collect::<String>();
        let child = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        if metadata.is_dir() {
            if name.starts_with('.')
                || profile.exclude.iter().any(|pattern| matches_pattern(&child, pattern))
                || (path.join(".obsidian").is_dir()
                    && !profile.include.iter().any(|dir| is_under(dir, &child) || is_under(&child, dir)))
            {
                continue;
            }
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(root) {
                continue;
            }
            collect_notes(root, &path, &child, profile, into)?;
        } else if path.extension().is_some_and(|value| value == "md")
            && !is_machinery(&name)
            && !profile.exclude.iter().any(|pattern| matches_pattern(&child, pattern))
            && (profile.include.is_empty() || profile.include.iter().any(|dir| is_under(&child, dir)))
        {
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(root) || child.trim() != child {
                continue;
            }
            if into.len() >= MAX_VAULT_NOTES {
                return Err(VaultError::TooManyNotes);
            }
            into.push((child, path));
        }
    }
    Ok(())
}

pub struct VaultEvidenceSource {
    notes: Vec<SnapshotNote>,
    /// Many-to-one: filename stem, frontmatter title, and each alias all key
    /// the same note. Ambiguity is resolved by the shortest reference path, and
    /// refused for that referent when two candidates tie.
    by_key: BTreeMap<String, Vec<usize>>,
}

impl VaultEvidenceSource {
    /// `scope` is a relative subdirectory of the snapshot or empty. A spoiler
    /// tier is a directory in every vault that has one, so it is expressed as a
    /// scope and there is no tier field anywhere in this file. `..`, an
    /// absolute scope, and a scope that holds no note are refused.
    ///
    /// A note under any vault-relative path in `withhold` is not admitted, so
    /// retrieval cannot return it; a world set in an era passes that era's
    /// withheld lore here and every other caller passes none.
    pub fn from_snapshot(snapshot: &VaultSnapshot, scope: &str, withhold: &[&str]) -> Result<Self, VaultError> {
        let scope = relative_dir(scope).ok_or_else(|| VaultError::Scope(scope.to_owned()))?;
        let notes: Vec<SnapshotNote> = snapshot
            .notes
            .iter()
            .filter(|note| scope.is_empty() || is_under(&note.reference, &scope))
            .filter(|note| !withhold.iter().any(|path| is_under(&note.reference, path)))
            .cloned()
            .collect();
        if notes.is_empty() && !scope.is_empty() {
            return Err(VaultError::Scope(scope));
        }
        let mut by_key: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, note) in notes.iter().enumerate() {
            let stem = Path::new(&note.reference)
                .file_stem()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            for key in [stem, note.title.clone()].iter().chain(&note.aliases) {
                let key = key.trim().to_lowercase();
                if !key.is_empty() {
                    by_key.entry(key).or_default().push(index);
                }
            }
        }
        Ok(Self { notes, by_key })
    }

    /// Exact key first, then a bounded keyword search. A referent whose exact
    /// match is ambiguous between two equally short paths resolves to nothing
    /// rather than to a guess.
    fn resolve(&self, referent: &str) -> Vec<usize> {
        let key = referent.trim().to_lowercase();
        if let Some(candidates) = self.by_key.get(&key) {
            let mut ranked: Vec<usize> = candidates.clone();
            ranked.sort_by_key(|index| {
                (
                    self.notes[*index].reference.len(),
                    self.notes[*index].reference.clone(),
                )
            });
            ranked.dedup();
            if ranked.len() == 1 {
                return ranked;
            }
            let shortest = self.notes[ranked[0]].reference.len();
            let tied = ranked
                .iter()
                .filter(|index| self.notes[**index].reference.len() == shortest)
                .count();
            return if tied == 1 {
                vec![ranked[0]]
            } else {
                Vec::new()
            };
        }
        let tokens: Vec<String> = key
            .split_whitespace()
            .filter(|token| token.len() > 2)
            .map(str::to_owned)
            .collect();
        if tokens.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(usize, usize)> = self
            .notes
            .iter()
            .enumerate()
            .filter_map(|(index, note)| {
                let title = note.title.to_lowercase();
                let body = note.body.to_lowercase();
                let score: usize = tokens
                    .iter()
                    .map(|token| {
                        usize::from(title.contains(token.as_str())) * 4
                            + body.matches(token.as_str()).count().min(8)
                    })
                    .sum();
                (score > 0).then_some((score, index))
            })
            .collect();
        scored.sort_by_key(|(score, index)| {
            (
                std::cmp::Reverse(*score),
                self.notes[*index].reference.clone(),
            )
        });
        scored
            .into_iter()
            .take(MAX_HITS_PER_REFERENT)
            .map(|(_, index)| index)
            .collect()
    }

    fn receipt(&self, index: usize, heading: Option<&str>) -> EvidenceReceipt {
        let note = &self.notes[index];
        EvidenceReceipt {
            reference: EvidenceRef::new(note.reference.clone()),
            excerpt: excerpt(&note.body, heading),
            source: note.title.clone(),
        }
    }
}

#[async_trait]
impl EvidenceSource for VaultEvidenceSource {
    async fn retrieve(&self, query: &EvidenceQuery) -> Result<Vec<EvidenceReceipt>, EvidenceError> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut receipts = Vec::new();
        for referent in &query.referents {
            let (target, heading) = match referent.split_once('#') {
                Some((target, heading)) => (target, Some(heading)),
                None => (referent.as_str(), None),
            };
            for index in self.resolve(target) {
                if receipts.len() >= MAX_VAULT_RECEIPTS {
                    return Ok(receipts);
                }
                if seen.insert(self.notes[index].reference.clone()) {
                    receipts.push(self.receipt(index, heading));
                }
                for link in self.notes[index].links.iter().take(MAX_LINK_FANOUT) {
                    if receipts.len() >= MAX_VAULT_RECEIPTS {
                        return Ok(receipts);
                    }
                    let (link_target, link_heading) = match link.split_once('#') {
                        Some((target, heading)) => (target, Some(heading)),
                        None => (link.as_str(), None),
                    };
                    for linked in self.resolve(link_target) {
                        if receipts.len() >= MAX_VAULT_RECEIPTS {
                            return Ok(receipts);
                        }
                        if seen.insert(self.notes[linked].reference.clone()) {
                            receipts.push(self.receipt(linked, link_heading));
                        }
                    }
                }
            }
        }
        Ok(receipts)
    }
}

/// A directory junction on Windows carries the reparse-point attribute
/// alongside the directory attribute, so `file_attributes` is the only signal
/// that distinguishes it from a real directory; elsewhere a symlink is enough
/// of a proxy for the same hazard.
#[cfg(windows)]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// A leading `---` line opens a frontmatter block that runs to the next `---`.
/// Absence is normal — whole vaults carry none — so the fallback is the whole
/// file as body. The block is split, never parsed as YAML: only `title:` and
/// `aliases:` are read, line-wise, and everything else is ignored.
fn split_frontmatter(text: &str) -> (&str, &str) {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = trimmed
        .strip_prefix("---\r\n")
        .or_else(|| trimmed.strip_prefix("---\n"))
    else {
        return ("", trimmed);
    };
    for (offset, line) in rest.match_indices('\n') {
        let candidate = rest[..offset].rsplit('\n').next().unwrap_or_default();
        if candidate.trim_end() == "---" {
            let start = offset - candidate.len();
            return (&rest[..start], &rest[offset + line.len()..]);
        }
    }
    ("", trimmed)
}

fn read_front_keys(front: &str) -> (Option<String>, Vec<String>) {
    let mut title = None;
    let mut aliases = Vec::new();
    let mut in_alias_list = false;
    for line in front.lines() {
        let unindented = line.trim_start();
        if let Some(item) = unindented.strip_prefix("- ")
            && in_alias_list
        {
            aliases.push(clean_scalar(item));
            continue;
        }
        in_alias_list = false;
        if let Some(value) = unindented.strip_prefix("title:") {
            let value = clean_scalar(value);
            if !value.is_empty() {
                title = Some(value);
            }
        } else if let Some(value) = unindented.strip_prefix("aliases:") {
            let value = value.trim();
            if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                aliases.extend(inner.split(',').map(clean_scalar).filter(|v| !v.is_empty()));
            } else if value.is_empty() {
                in_alias_list = true;
            } else {
                aliases.push(clean_scalar(value));
            }
        }
    }
    (
        title,
        aliases.into_iter().filter(|v| !v.is_empty()).collect(),
    )
}

fn clean_scalar(value: &str) -> String {
    value
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .to_owned()
}

/// Three forms: `[[Target]]`, `[[Target|display]]`, and `[[Target#Heading]]`.
/// The display half is discarded; the heading half is kept, because it seeks
/// the excerpt.
fn wikilink_targets(body: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut rest = body;
    while let Some(open) = rest.find("[[") {
        rest = &rest[open + 2..];
        let Some(close) = rest.find("]]") else {
            break;
        };
        let inner = &rest[..close];
        rest = &rest[close + 2..];
        let target = inner.split('|').next().unwrap_or_default().trim();
        if !target.is_empty() && !targets.iter().any(|seen| seen == target) {
            targets.push(target.to_owned());
        }
    }
    targets
}

/// The named heading's section when one was asked for, else the head of the
/// body. Cut at a char boundary, because a reference is bytes and an excerpt is
/// text.
fn excerpt(body: &str, heading: Option<&str>) -> String {
    let region = heading
        .and_then(|heading| heading_section(body, heading))
        .unwrap_or(body);
    let region = region.trim();
    match region.char_indices().nth(MAX_EXCERPT_CHARS) {
        None => region.to_owned(),
        Some((cut, _)) => region[..cut].to_owned(),
    }
}

fn heading_section<'a>(body: &'a str, heading: &str) -> Option<&'a str> {
    let wanted = heading.trim().to_lowercase();
    let mut start = None;
    let mut level = 0usize;
    let mut offset = 0usize;
    for line in body.split_inclusive('\n') {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if hashes > 0 {
            let text = line[hashes..].trim().to_lowercase();
            match start {
                None if text == wanted => {
                    start = Some(offset + line.len());
                    level = hashes;
                }
                Some(begin) if hashes <= level => return Some(&body[begin..offset]),
                _ => {}
            }
        }
        offset += line.len();
    }
    start.map(|begin| &body[begin..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn profile(root: &Path) -> VaultProfile {
        VaultProfile {
            name: "fixture".into(),
            root: root.to_path_buf(),
            ..VaultProfile::default()
        }
    }

    fn snapshot(root: &Path) -> VaultSnapshot {
        VaultSnapshot::build(&profile(root)).unwrap()
    }

    fn open(root: &Path, scope: &str) -> Result<VaultEvidenceSource, VaultError> {
        VaultEvidenceSource::from_snapshot(&VaultSnapshot::build(&profile(root))?, scope, &[])
    }

    fn fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            "Public/Places/Low Sere.md",
            "The sere runs dry nine months a year.\nSee [[Rain Gate]] and [[Rain Gate|the gate]].\n",
        );
        write(
            root,
            "Public/Places/Rain Gate.md",
            "---\ntitle: The Rain Gate\naliases:\n  - Gate of Rain\n  - Hinge\nstatus: canonical\n---\n# Body\nWater enters here.\n\n## Tolls\nA toll of one is charged.\n",
        );
        write(root, "Public/index.md", "Public index.\n");
        write(root, "Public/World/index.md", "World index, deeper.\n");
        write(
            root,
            "Spoilers/Dungeons/Provenance.md",
            "The hinge was built by the drowned. Link: [[Low Sere#Nothing]]\n",
        );
        directory
    }

    fn query(referents: &[&str]) -> EvidenceQuery {
        EvidenceQuery {
            referents: referents.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    /// Spec test 14. References are vault-relative paths, every wikilink form
    /// resolves to the same note as the bare one, an ambiguous stem resolves to
    /// the shortest path, the excerpt is bounded, and a source opened on
    /// `Public` cannot see `Spoilers`.
    #[tokio::test]
    async fn the_vault_resolves_titles_aliases_and_wikilinks_inside_its_scope() {
        let directory = fixture();
        let whole = open(directory.path(), "").unwrap();

        let receipts = whole.retrieve(&query(&["Low Sere"])).await.unwrap();
        assert_eq!(
            receipts[0].reference,
            EvidenceRef::new("Public/Places/Low Sere.md"),
            "a reference is the vault-relative path, forward-slashed"
        );
        // The bare and the piped link are one target, and the linked note came
        // back through the one-hop fanout.
        assert!(
            receipts
                .iter()
                .any(|receipt| receipt.reference == EvidenceRef::new("Public/Places/Rain Gate.md"))
        );

        // Frontmatter title and alias key the same note as the stem does.
        for name in ["Rain Gate", "The Rain Gate", "Gate of Rain", "hinge"] {
            let hit = whole.retrieve(&query(&[name])).await.unwrap();
            assert_eq!(
                hit[0].reference,
                EvidenceRef::new("Public/Places/Rain Gate.md"),
                "{name} did not resolve to the note"
            );
        }

        // A heading link seeks its section rather than the head of the body.
        let heading = whole.retrieve(&query(&["Rain Gate#Tolls"])).await.unwrap();
        assert!(heading[0].excerpt.contains("toll of one"));
        assert!(!heading[0].excerpt.contains("Water enters here"));

        // Two `index.md` notes; the shallower path wins.
        let ambiguous = whole.retrieve(&query(&["index"])).await.unwrap();
        assert_eq!(
            ambiguous[0].reference,
            EvidenceRef::new("Public/index.md"),
            "an ambiguous stem resolved to the deeper path"
        );

        for receipt in whole
            .retrieve(&query(&["Low Sere", "index"]))
            .await
            .unwrap()
        {
            assert!(receipt.excerpt.chars().count() <= MAX_EXCERPT_CHARS);
            assert!(receipt.reference.text().trim() == receipt.reference.text());
            assert!(!receipt.reference.text().is_empty());
        }
        assert!(
            whole
                .retrieve(&query(&["Low Sere", "Provenance", "index"]))
                .await
                .unwrap()
                .len()
                <= MAX_VAULT_RECEIPTS
        );

        // The spoiler tier is a directory, so it is a scope.
        let public = open(directory.path(), "Public").unwrap();
        assert!(
            public
                .retrieve(&query(&["Provenance"]))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            whole
                .retrieve(&query(&["Provenance"]))
                .await
                .unwrap()
                .iter()
                .any(|receipt| receipt.reference
                    == EvidenceRef::new("Spoilers/Dungeons/Provenance.md")),
            "the unscoped source should still read the spoiler subtree"
        );
    }

    /// The scope check at `open` only bounds the scope string; the walk itself
    /// must bound every step, because a junction planted after `open` (or
    /// simply present in the tree) is a directory as far as `read_dir` is
    /// concerned. `collect_notes` now canonicalizes every directory and note it
    /// visits and admits it only when the canonical form still starts with the
    /// vault's canonical root, and it refuses to descend into a directory
    /// entry that is itself a reparse point.
    ///
    /// A junction needs no privilege on Windows, so this is reachable by
    /// anyone who can write inside the configured vault.
    #[cfg(windows)]
    #[tokio::test]
    async fn soul_a_junction_inside_the_root_reads_a_note_outside_it() {
        let directory = fixture();
        let outside = tempfile::tempdir().unwrap();
        write(
            outside.path(),
            "Secret.md",
            "The vault root does not cover me.\n",
        );
        let link = directory.path().join("Public").join("Escape");
        let made = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link.display().to_string(),
                &outside.path().display().to_string(),
            ])
            .output();
        if made.is_err() || !link.exists() {
            eprintln!("skipped: this environment cannot create a directory junction");
            return;
        }

        let source = open(directory.path(), "Public").unwrap();
        let receipts = source.retrieve(&query(&["Secret"])).await.unwrap();
        assert!(
            receipts.is_empty(),
            "a note outside the configured root was read and handed back as {:?}",
            receipts
                .iter()
                .map(|receipt| receipt.reference.text().to_owned())
                .collect::<Vec<_>>()
        );
    }

    /// Soul. Two bounds and one promise. A note over `MAX_NOTE_BYTES` is
    /// skipped on its metadata, so it is never read into memory and never
    /// reaches a receipt; and neither `open` nor `retrieve` writes anything,
    /// asserted against the tree's own bytes and modification times rather than
    /// against the doc comment.
    #[tokio::test]
    async fn soul_an_oversized_note_is_never_read_and_the_reader_never_writes() {
        let directory = fixture();
        let root = directory.path();
        let huge = format!(
            "---\ntitle: The Long Note\n---\n{}\n",
            "obese ".repeat(usize::try_from(MAX_NOTE_BYTES).unwrap() / 4)
        );
        assert!(u64::try_from(huge.len()).unwrap() > MAX_NOTE_BYTES);
        write(root, "Public/Places/Long Note.md", &huge);

        let before = tree(root);
        let source = open(root, "").unwrap();
        for name in ["Long Note", "The Long Note", "obese"] {
            let receipts = source.retrieve(&query(&[name])).await.unwrap();
            assert!(
                receipts
                    .iter()
                    .all(|receipt| receipt.reference
                        != EvidenceRef::new("Public/Places/Long Note.md")),
                "{name} returned a note over the byte cap"
            );
        }
        assert_eq!(before, tree(root), "the reader changed the vault");
    }

    /// Every file under `root`, by relative path, length, and modification
    /// time: what a read-only reader must leave exactly as it found it.
    fn tree(root: &Path) -> BTreeMap<String, (u64, std::time::SystemTime)> {
        let mut found = BTreeMap::new();
        let mut paths = Vec::new();
        collect_all(root, &mut paths);
        for path in paths {
            let metadata = std::fs::metadata(&path).unwrap();
            found.insert(
                path.strip_prefix(root).unwrap().display().to_string(),
                (metadata.len(), metadata.modified().unwrap()),
            );
        }
        found
    }

    fn collect_all(directory: &Path, into: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_all(&path, into);
            } else {
                into.push(path);
            }
        }
    }

    /// `MAX_VAULT_RECEIPTS` is the cap the module names, and the reason it
    /// gives is that a session citing everything still fits in one patch. The
    /// guard is checked once per top-level referent and again per receipt a
    /// link's own fanout would add, so a keyword-resolving link that hands
    /// back up to `MAX_HITS_PER_REFERENT` notes can never push the total past
    /// the cap.
    #[tokio::test]
    async fn soul_the_link_fanout_overshoots_the_receipt_cap() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        // Enough plain notes to walk the receipt count up to the cap, each one
        // resolving by its own stem and linking nowhere.
        for index in 0..MAX_VAULT_RECEIPTS {
            write(root, &format!("plain{index}.md"), "A plain note.\n");
        }
        // One note whose single wikilink resolves by keyword, not by key, to
        // three notes at once.
        write(root, "hub.md", "See [[quarry stone]].\n");
        for index in 0..MAX_HITS_PER_REFERENT {
            write(
                root,
                &format!("quarry{index}.md"),
                "quarry stone quarry stone\n",
            );
        }
        let source = open(root, "").unwrap();

        let mut referents: Vec<String> = (0..MAX_VAULT_RECEIPTS - 1)
            .map(|index| format!("plain{index}"))
            .collect();
        referents.push("hub".to_owned());
        let receipts = source.retrieve(&EvidenceQuery { referents }).await.unwrap();
        assert!(
            receipts.len() <= MAX_VAULT_RECEIPTS,
            "one call returned {} receipts against a cap of {MAX_VAULT_RECEIPTS}",
            receipts.len()
        );
    }

    /// `seed_once` maps `VaultError` straight into `RuntimeCommandError::Payload`,
    /// so the string reaches the owner's command receipt. The reference format
    /// this module hands back is deliberately vault-relative, and `VaultError`
    /// now carries no absolute filesystem path either: `Root` names no path,
    /// and `Scope` carries only the caller-supplied scope string.
    #[test]
    fn soul_a_vault_error_carries_an_absolute_path() {
        let directory = fixture();
        let root = directory.path();
        for (case, opened) in [
            (
                "an escaping scope",
                open(root, "Public/../.."),
            ),
            // The reachable misconfiguration: `GHOSTLIGHT_SEED_VAULT_ROOT`
            // naming something that is not a directory.
            (
                "a root that is a file",
                open(&root.join("Public/index.md"), ""),
            ),
        ] {
            let Err(error) = opened else {
                panic!("{case} was admitted");
            };
            let message = error.to_string();
            assert!(
                !message.contains(&root.display().to_string()) && !message.contains(":\\"),
                "{case} handed back an absolute path: {message}"
            );
        }
    }

    /// Spec test 15. The scope is a corner of a configured vault, never a read
    /// primitive over the filesystem.
    #[test]
    fn a_vault_scope_cannot_escape_its_root() {
        let directory = fixture();
        let root = directory.path();
        for scope in ["..", "../..", "Public/../..", "Public/../../etc"] {
            assert!(
                open(root, scope).is_err(),
                "{scope} was admitted"
            );
        }
        let absolute = root.join("Public");
        assert!(open(root, &absolute.display().to_string()).is_err());
        assert!(open(root, "Public").is_ok());
    }

    /// Two trees with the same bytes, made in a different order, at different
    /// paths and with shuffled modification times, are one snapshot: one id, one
    /// byte string. The root and the clock are not part of it.
    #[test]
    fn a_snapshot_is_deterministic() {
        let first = fixture();
        let second = tempfile::tempdir().unwrap();
        for (relative, text) in [
            ("Spoilers/Dungeons/Provenance.md", "The hinge was built by the drowned. Link: [[Low Sere#Nothing]]\n"),
            ("Public/World/index.md", "World index, deeper.\n"),
            ("Public/index.md", "Public index.\n"),
            ("Public/Places/Rain Gate.md", "---\ntitle: The Rain Gate\naliases:\n  - Gate of Rain\n  - Hinge\nstatus: canonical\n---\n# Body\nWater enters here.\n\n## Tolls\nA toll of one is charged.\n"),
            ("Public/Places/Low Sere.md", "The sere runs dry nine months a year.\nSee [[Rain Gate]] and [[Rain Gate|the gate]].\n"),
        ] {
            write(second.path(), relative, text);
        }
        let mut paths = Vec::new();
        collect_all(second.path(), &mut paths);
        for (age, path) in paths.iter().enumerate() {
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 * (age as u64 + 1));
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        let a = snapshot(first.path());
        let b = snapshot(second.path());
        assert_eq!(a.id(), b.id());
        assert_eq!(a.to_bytes(), b.to_bytes());
        assert_eq!(a.id().as_str().len(), 64);
        assert_eq!(a.note_count(), 5);
        assert_eq!(a.id(), snapshot(first.path()).id());
    }

    #[test]
    fn re_import_of_unchanged_bytes_is_a_no_op() {
        let vault = fixture();
        let store = tempfile::tempdir().unwrap();
        let built = snapshot(vault.path());
        assert_eq!(
            built.import_into(store.path()).unwrap(),
            ImportOutcome::Imported(built.id().clone())
        );
        let stored = store.path().join(format!("{}.cc", built.id()));
        let before = std::fs::read(&stored).unwrap();
        let listing = || {
            let mut names: Vec<_> = std::fs::read_dir(store.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let names = listing();
        assert_eq!(names.len(), 1, "an import leaves exactly one file: {names:?}");

        let again = snapshot(vault.path());
        assert_eq!(
            again.import_into(store.path()).unwrap(),
            ImportOutcome::AlreadyImported(built.id().clone())
        );
        assert_eq!(before, std::fs::read(&stored).unwrap());
        assert_eq!(names, listing());

        let loaded = VaultSnapshot::load(store.path(), built.id()).unwrap();
        assert_eq!(loaded, built);
    }

    #[test]
    fn a_missing_or_foreign_snapshot_is_refused_on_load() {
        let vault = fixture();
        let store = tempfile::tempdir().unwrap();
        let built = snapshot(vault.path());
        assert!(matches!(
            VaultSnapshot::load(store.path(), built.id()),
            Err(VaultError::NotImported)
        ));
        // A file under one id that holds another snapshot is not that snapshot.
        write(vault.path(), "Public/extra.md", "extra\n");
        let other = snapshot(vault.path());
        other.import_into(store.path()).unwrap();
        std::fs::rename(
            store.path().join(format!("{}.cc", other.id())),
            store.path().join(format!("{}.cc", built.id())),
        )
        .unwrap();
        assert!(matches!(
            VaultSnapshot::load(store.path(), built.id()),
            Err(VaultError::Corrupt)
        ));
    }

    #[test]
    fn one_byte_of_an_admitted_note_changes_the_id_and_an_excluded_folder_does_not() {
        let vault = fixture();
        write(vault.path(), "Brainstorming/idea.md", "first\n");
        write(vault.path(), ".obsidian/workspace.md", "first\n");
        let profile = VaultProfile {
            exclude: vec!["Brainstorming".into()],
            ..profile(vault.path())
        };
        let base = VaultSnapshot::build(&profile).unwrap();

        write(vault.path(), "Brainstorming/idea.md", "second\n");
        write(vault.path(), ".obsidian/workspace.md", "second\n");
        write(vault.path(), "Brainstorming/new.md", "new\n");
        assert_eq!(VaultSnapshot::build(&profile).unwrap().id(), base.id());

        write(vault.path(), "Public/index.md", "Public index!\n");
        assert_ne!(VaultSnapshot::build(&profile).unwrap().id(), base.id());
        write(vault.path(), "Public/index.md", "Public index.\n");
        assert_eq!(VaultSnapshot::build(&profile).unwrap().id(), base.id());

        // The profile is part of the id: the same bytes under another name or
        // another exclusion are another snapshot.
        let renamed = VaultProfile {
            name: "other".into(),
            ..profile.clone()
        };
        assert_ne!(VaultSnapshot::build(&renamed).unwrap().id(), base.id());
        assert_ne!(snapshot(vault.path()).id(), base.id());
    }

    #[tokio::test]
    async fn live_edits_do_not_reach_a_snapshot() {
        let vault = fixture();
        let built = snapshot(vault.path());
        let source = VaultEvidenceSource::from_snapshot(&built, "", &[]).unwrap();
        let ask = || query(&["Rain Gate#Tolls", "Low Sere", "Provenance"]);
        let before = source.retrieve(&ask()).await.unwrap();

        write(vault.path(), "Public/Places/Rain Gate.md", "---\ntitle: Gone\n---\nRewritten.\n");
        std::fs::remove_file(vault.path().join("Public/Places/Low Sere.md")).unwrap();
        write(vault.path(), "Public/Places/New.md", "A new place, [[Rain Gate]].\n");

        let after = source.retrieve(&ask()).await.unwrap();
        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(&after) {
            assert_eq!((&b.reference, &b.excerpt, &b.source), (&a.reference, &a.excerpt, &a.source));
        }
        let rebuilt = VaultEvidenceSource::from_snapshot(&built, "", &[]).unwrap();
        assert!(rebuilt.retrieve(&query(&["New"])).await.unwrap().is_empty());
        assert_ne!(snapshot(vault.path()).id(), built.id());
    }

    #[test]
    fn dot_directories_and_nested_vaults_are_skipped_unless_included() {
        let vault = tempfile::tempdir().unwrap();
        let root = vault.path();
        write(root, "Top.md", "top\n");
        write(root, ".git/notes.md", "git\n");
        write(root, ".quartz-build/page.md", "build\n");
        write(root, "Docs/.hidden/secret.md", "hidden\n");
        write(root, "Nested/.obsidian/app.json", "{}\n");
        write(root, "Nested/Inner.md", "inner\n");
        write(root, "Nested/Deeper/Leaf.md", "leaf\n");
        write(root, "Docs/Page.md", "<div class=\"card\"><p>raw html stays</p></div>\n");

        let default = snapshot(root);
        let references: Vec<_> = default.notes.iter().map(|note| note.reference.as_str()).collect();
        assert_eq!(references, ["Docs/Page.md", "Top.md"]);
        assert!(default.notes[0].body.contains("<p>raw html stays</p>"));

        for include in ["Nested", "Nested/Deeper"] {
            let named = VaultSnapshot::build(&VaultProfile {
                include: vec![include.into()],
                ..profile(root)
            })
            .unwrap();
            assert!(
                named.notes.iter().any(|note| note.reference.starts_with("Nested/")),
                "including {include} did not admit the nested vault"
            );
            assert!(named.notes.iter().all(|note| note.reference.starts_with(include)));
        }

        // The nested vault, as its own root, is a vault of its own.
        let own = snapshot(&root.join("Nested"));
        assert_eq!(own.note_count(), 2);
    }

    #[test]
    fn include_and_scope_narrow_the_import_and_references_stay_root_relative() {
        let vault = fixture();
        let included = VaultSnapshot::build(&VaultProfile {
            include: vec!["Public/Places".into()],
            ..profile(vault.path())
        })
        .unwrap();
        assert_eq!(included.note_count(), 2);
        let scoped = VaultSnapshot::build(&VaultProfile {
            scope: "Public/Places".into(),
            ..profile(vault.path())
        })
        .unwrap();
        assert_eq!(scoped.note_count(), 2);
        assert!(scoped.notes.iter().all(|note| note.reference.starts_with("Public/Places/")));
        assert!(VaultSnapshot::build(&VaultProfile { scope: "../x".into(), ..profile(vault.path()) }).is_err());
        assert!(VaultSnapshot::build(&VaultProfile { exclude: vec!["/abs".into()], ..profile(vault.path()) }).is_err());
    }

    fn listing(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Stores `rows` as the file a snapshot of `id` would be, however wrong.
    fn plant(directory: &Path, id: &SnapshotId, rows: &[CultCacheEnvelope]) {
        let path = directory.join(format!("{id}.cc"));
        {
            let mut store = OwnedRedbMessagePackBackingStore::new(&path).unwrap();
            for row in rows {
                store.push(row).unwrap();
            }
        }
        let _ = std::fs::remove_file(sidecar(&path));
    }

    fn row(key: &str, payload: Vec<u8>) -> CultCacheEnvelope {
        CultCacheEnvelope {
            key: key.into(),
            r#type: VAULT_SNAPSHOT_SCHEMA.into(),
            payload,
            stored_at: SNAPSHOT_STORED_AT.into(),
            schema_id: Some(VAULT_SNAPSHOT_SCHEMA.into()),
        }
    }

    /// Every way a stored file can fail to be the snapshot of its name is
    /// Corrupt, one condition at a time; the honest file loads.
    #[test]
    fn load_refuses_a_row_that_is_wrong_in_any_one_way() {
        let vault = fixture();
        let built = snapshot(vault.path());
        let id = built.id();
        write(vault.path(), "Public/extra.md", "extra\n");
        let other = snapshot(vault.path());
        let honest = row(id.as_str(), built.to_bytes());
        let non_canonical = rmp_serde::to_vec(&built).unwrap();
        assert_ne!(non_canonical, built.to_bytes());
        assert_eq!(rmp_serde::from_slice::<VaultSnapshot>(&non_canonical).unwrap(), built);

        let cases: Vec<(&str, Vec<CultCacheEnvelope>)> = vec![
            ("no rows", vec![]),
            ("two rows", vec![honest.clone(), row("second", built.to_bytes())]),
            ("foreign type", vec![CultCacheEnvelope { r#type: "other.v1".into(), ..honest.clone() }]),
            ("no schema id", vec![CultCacheEnvelope { schema_id: None, ..honest.clone() }]),
            (
                "foreign schema id",
                vec![CultCacheEnvelope { schema_id: Some("other.v1".into()), ..honest.clone() }],
            ),
            ("foreign key", vec![row(other.id().as_str(), built.to_bytes())]),
            ("another snapshot's bytes", vec![row(id.as_str(), other.to_bytes())]),
            ("a non-canonical encoding", vec![row(id.as_str(), non_canonical)]),
            ("garbage payload", vec![row(id.as_str(), b"not msgpack".to_vec())]),
        ];
        for (label, rows) in cases {
            let store = tempfile::tempdir().unwrap();
            plant(store.path(), id, &rows);
            assert!(
                matches!(VaultSnapshot::load(store.path(), id), Err(VaultError::Corrupt)),
                "{label} loaded"
            );
        }
        let store = tempfile::tempdir().unwrap();
        plant(store.path(), id, &[honest]);
        assert_eq!(&VaultSnapshot::load(store.path(), id).unwrap(), &built);
    }

    /// A stored file that is not a snapshot of its name is replaced by an
    /// import, never reported as already imported.
    #[test]
    fn a_poisoned_store_entry_is_replaced_not_reported_as_imported() {
        let vault = fixture();
        let built = snapshot(vault.path());
        for poison in [Vec::new(), b"definitely not a store".to_vec()] {
            let store = tempfile::tempdir().unwrap();
            let path = store.path().join(format!("{}.cc", built.id()));
            std::fs::write(&path, &poison).unwrap();
            assert!(matches!(VaultSnapshot::load(store.path(), built.id()), Err(VaultError::Corrupt)));
            assert_eq!(
                built.import_into(store.path()).unwrap(),
                ImportOutcome::Imported(built.id().clone())
            );
            assert_eq!(VaultSnapshot::load(store.path(), built.id()).unwrap(), built);
            assert_eq!(listing(store.path()), [format!("{}.cc", built.id())]);
        }
        // A well-formed store holding another snapshot's row is replaced too.
        let store = tempfile::tempdir().unwrap();
        plant(store.path(), built.id(), &[row(built.id().as_str(), b"x".to_vec())]);
        assert!(built.import_into(store.path()).unwrap() == ImportOutcome::Imported(built.id().clone()));
        assert_eq!(VaultSnapshot::load(store.path(), built.id()).unwrap(), built);
    }

    /// Importers racing on one snapshot all succeed and leave one loadable file.
    #[test]
    fn concurrent_imports_of_one_snapshot_leave_one_loadable_file() {
        let vault = fixture();
        let built = std::sync::Arc::new(snapshot(vault.path()));
        for _ in 0..8 {
            let store = tempfile::tempdir().unwrap();
            let directory = std::sync::Arc::new(store.path().to_path_buf());
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    let (built, directory) = (built.clone(), directory.clone());
                    std::thread::spawn(move || {
                        let imported = built.import_into(&directory).unwrap();
                        let loaded = VaultSnapshot::load(&directory, built.id()).unwrap();
                        (imported, loaded)
                    })
                })
                .collect();
            for worker in workers {
                let (_, loaded) = worker.join().unwrap();
                assert_eq!(&loaded, &*built);
            }
            assert_eq!(listing(store.path()), [format!("{}.cc", built.id())]);
            assert_eq!(
                built.import_into(store.path()).unwrap(),
                ImportOutcome::AlreadyImported(built.id().clone())
            );
        }
    }

    /// An import that cannot publish says so: a directory squatting on the
    /// snapshot's name is an error, not a snapshot already held.
    #[test]
    fn an_import_that_cannot_publish_is_an_error() {
        let vault = fixture();
        let built = snapshot(vault.path());
        let store = tempfile::tempdir().unwrap();
        let squatter = store.path().join(format!("{}.cc", built.id()));
        std::fs::create_dir_all(squatter.join("inside")).unwrap();
        assert!(matches!(built.import_into(store.path()), Err(VaultError::Store)));
        assert_eq!(listing(store.path()), [format!("{}.cc", built.id())]);
    }

    #[test]
    fn load_leaves_the_store_directory_as_it_found_it() {
        let vault = fixture();
        let built = snapshot(vault.path());
        let store = tempfile::tempdir().unwrap();
        built.import_into(store.path()).unwrap();
        let file = store.path().join(format!("{}.cc", built.id()));
        let before = std::fs::read(&file).unwrap();
        for _ in 0..2 {
            VaultSnapshot::load(store.path(), built.id()).unwrap();
        }
        assert_eq!(listing(store.path()), [format!("{}.cc", built.id())]);
        assert_eq!(before, std::fs::read(&file).unwrap());
    }

    /// A scope that is a file, or a link out of the root, is refused as Scope;
    /// a scope that holds no note is refused; an empty vault with no scope is
    /// an empty source.
    #[test]
    fn a_scope_must_be_a_directory_inside_the_root_holding_a_note() {
        let vault = fixture();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "Leak.md", "leak\n");
        assert!(matches!(
            VaultSnapshot::build(&VaultProfile { scope: "Public/index.md".into(), ..profile(vault.path()) }),
            Err(VaultError::Scope(_))
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), vault.path().join("Out")).unwrap();
            assert!(matches!(
                VaultSnapshot::build(&VaultProfile { scope: "Out".into(), ..profile(vault.path()) }),
                Err(VaultError::Scope(_))
            ));
        }
        let built = snapshot(vault.path());
        assert!(matches!(VaultEvidenceSource::from_snapshot(&built, "Nowhere", &[]), Err(VaultError::Scope(_))));
        assert!(VaultEvidenceSource::from_snapshot(&built, "Spoilers", &[]).is_ok());
        let empty = tempfile::tempdir().unwrap();
        assert!(VaultEvidenceSource::from_snapshot(&snapshot(empty.path()), "", &[]).is_ok());
        assert!(matches!(
            VaultEvidenceSource::from_snapshot(&snapshot(empty.path()), "Spoilers", &[]),
            Err(VaultError::Scope(_))
        ));
    }

    /// A name that does not survive trimming cannot be a reference.
    #[test]
    fn a_note_whose_name_begins_with_a_space_is_not_admitted() {
        let vault = tempfile::tempdir().unwrap();
        write(vault.path(), "Good.md", "good\n");
        write(vault.path(), " Padded.md", "padded\n");
        assert_eq!(references(&snapshot(vault.path())), ["Good.md"]);
    }

    fn references(snapshot: &VaultSnapshot) -> Vec<&str> {
        snapshot.notes.iter().map(|note| note.reference.as_str()).collect()
    }

    /// The same note checked out with CRLF line endings is the same snapshot,
    /// down to the stored body and digest.
    #[test]
    fn crlf_and_lf_checkouts_are_one_snapshot() {
        let lf = tempfile::tempdir().unwrap();
        let crlf = tempfile::tempdir().unwrap();
        write(lf.path(), "A.md", "---\ntitle: Alpha\n---\nline one\nline two\n");
        write(crlf.path(), "A.md", "---\r\ntitle: Alpha\r\n---\r\nline one\r\nline two\r\n");
        let (a, b) = (snapshot(lf.path()), snapshot(crlf.path()));
        assert_eq!(a.id(), b.id());
        assert_eq!(a.to_bytes(), b.to_bytes());
        assert_eq!(b.notes[0].title, "Alpha");
        assert!(!b.notes[0].body.contains('\r'));
    }

    /// Include and exclude are part of the id even when they change no note.
    #[test]
    fn include_and_exclude_are_in_the_id_even_when_they_admit_the_same_notes() {
        let vault = fixture();
        let base = snapshot(vault.path());
        let excluded = VaultSnapshot::build(&VaultProfile {
            exclude: vec!["Nothing Here".into()],
            ..profile(vault.path())
        })
        .unwrap();
        let included = VaultSnapshot::build(&VaultProfile {
            include: vec!["Public".into(), "Spoilers".into()],
            ..profile(vault.path())
        })
        .unwrap();
        assert_eq!(excluded.note_count(), base.note_count());
        assert_eq!(included.note_count(), base.note_count());
        assert_ne!(excluded.id(), base.id());
        assert_ne!(included.id(), base.id());
        assert_ne!(excluded.id(), included.id());
        // The two lists are not interchangeable.
        let swapped = VaultSnapshot::build(&VaultProfile {
            exclude: vec!["Public".into(), "Spoilers".into()],
            ..profile(vault.path())
        })
        .unwrap();
        assert_ne!(swapped.id(), included.id());
        assert_eq!(base.profile().root, PathBuf::new());
        assert_eq!(base.profile().name, "fixture");
        assert_eq!(excluded.profile().exclude, ["Nothing Here"]);
    }

    /// Exclusion names files and globs, and repository machinery is never lore.
    #[test]
    fn file_and_glob_excludes_and_machinery_files_keep_notes_out() {
        let vault = tempfile::tempdir().unwrap();
        let root = vault.path();
        for note in [
            "Keep.md",
            "Spoilers.md",
            "AGENTS.md",
            "claude.md",
            "Sub/README.md",
            "Sub/Deep/CLAUDE.md",
            "Sub/Note.md",
            "static/vendor/page.md",
            "Stories/Coordinator Strategy.md",
            "Stories/One/Coordinator Strategy.md",
            "Stories/One/Branch Map.md",
            "Stories/One/Kept.md",
            "Stories/Two/Coordinator Strategy.md",
            "Stories/Two/Deep/Coordinator Strategy.md",
        ] {
            write(root, note, "x\n");
        }
        let built = VaultSnapshot::build(&VaultProfile {
            exclude: vec![
                "Spoilers.md".into(),
                "static".into(),
                "Stories/*/Coordinator Strategy.md".into(),
                "Stories/*/Branch Map.md".into(),
            ],
            ..profile(root)
        })
        .unwrap();
        assert_eq!(
            references(&built),
            [
                "Keep.md",
                "Stories/Coordinator Strategy.md",
                "Stories/One/Kept.md",
                "Stories/Two/Deep/Coordinator Strategy.md",
                "Sub/Note.md",
            ]
        );
        // `*` stays inside one component and may sit inside a name.
        assert!(matches_pattern("Stories/One/x.md", "Stories/*/x.md"));
        assert!(!matches_pattern("Stories/One/Two/x.md", "Stories/*/x.md"));
        assert!(matches_pattern("Game Design/a/b.md", "Game*"));
        assert!(!matches_pattern("Game", "Game Design"));
    }

    /// A backslash pattern is refused with a clear error, never matched against
    /// nothing; an empty pattern and a wildcard include are refused too.
    #[test]
    fn a_backslash_or_empty_pattern_is_refused_at_build() {
        let vault = fixture();
        for exclude in ["Public\\Places", "Stories\\*\\Map.md", ""] {
            let error = VaultSnapshot::build(&VaultProfile {
                exclude: vec![exclude.into()],
                ..profile(vault.path())
            })
            .unwrap_err();
            assert!(
                matches!(error, VaultError::Pattern(_) | VaultError::Scope(_)),
                "{exclude:?} gave {error:?}"
            );
        }
        let backslash = VaultSnapshot::build(&VaultProfile {
            exclude: vec!["Public\\Places".into()],
            ..profile(vault.path())
        })
        .unwrap_err();
        assert!(matches!(backslash, VaultError::Pattern(ref text) if text == "Public\\Places"));
        assert!(backslash.to_string().contains("forward slashes"));
        assert!(matches!(
            VaultSnapshot::build(&VaultProfile { include: vec!["Pub*".into()], ..profile(vault.path()) }),
            Err(VaultError::Pattern(_))
        ));
        assert!(matches!(
            VaultSnapshot::build(&VaultProfile { include: vec!["a\\b".into()], ..profile(vault.path()) }),
            Err(VaultError::Pattern(_))
        ));
    }

    /// The import records which snapshot a profile last produced; the server
    /// reads that record and nothing else. A name that is not a file name, or a
    /// record that is not an id, is refused.
    #[test]
    fn an_import_records_its_snapshot_as_the_profiles_current_one() {
        let vault = fixture();
        let built = snapshot(vault.path());
        let store = tempfile::tempdir().unwrap();
        built.import_into(store.path()).unwrap();
        assert!(matches!(
            VaultSnapshot::current_id(store.path(), "fixture"),
            Err(VaultError::NotImported)
        ));
        built.record_current(store.path()).unwrap();
        built.record_current(store.path()).unwrap();
        assert_eq!(&VaultSnapshot::current_id(store.path(), "fixture").unwrap(), built.id());
        for name in ["", "../fixture", "Fixture", "a/b"] {
            assert!(
                matches!(VaultSnapshot::current_id(store.path(), name), Err(VaultError::NotImported)),
                "{name:?}"
            );
        }
        std::fs::write(store.path().join("fixture.current"), "../../etc/passwd").unwrap();
        assert!(matches!(
            VaultSnapshot::current_id(store.path(), "fixture"),
            Err(VaultError::Corrupt)
        ));
    }

    /// The seed's premise is the shallowest index note's opening, bounded.
    #[test]
    fn the_premise_is_the_entry_notes_opening() {
        let vault = fixture();
        assert_eq!(snapshot(vault.path()).premise().as_deref(), Some("Public index."));
        let long = tempfile::tempdir().unwrap();
        write(long.path(), "Zed.md", &"x".repeat(MAX_EXCERPT_CHARS + 50));
        assert_eq!(snapshot(long.path()).premise().unwrap().chars().count(), MAX_EXCERPT_CHARS);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(snapshot(empty.path()).premise(), None);
    }

    /// The production table is the one place a profile is written: Zyphos is
    /// Eusocial Interbeing without its design and inspiration folders, and
    /// every name is a valid pointer name.
    #[test]
    fn the_production_table_names_four_vaults_rooted_under_the_hosts_base() {
        let base = Path::new("/vaults");
        assert_eq!(
            production_vault_names().collect::<Vec<_>>(),
            ["aetheria", "zyphos", "delvehold", "avatar"]
        );
        let zyphos = production_profile("zyphos", base).unwrap();
        assert_eq!(zyphos.root, base.join("Zyphos/Eusocial Interbeing"));
        assert_eq!(zyphos.exclude, ["Game Design", "Inspirations"]);
        assert!(production_profile("nowhere", base).is_none());
        let store = Path::new("/store");
        for name in production_vault_names() {
            assert!(current_path(store, name).is_ok(), "{name}");
        }
    }

    /// Real vaults, read-only. `GHOSTLIGHT_VAULT_SMOKE` names a directory that
    /// holds byte-for-byte copies of `AetheriaLore`, `Zyphos`, `Delvehold` and
    /// `Avatar`, laid out as the production table's roots expect.
    #[test]
    #[ignore = "needs the real vaults"]
    fn real_vaults_build() {
        let base = PathBuf::from(std::env::var("GHOSTLIGHT_VAULT_SMOKE").unwrap());
        for name in production_vault_names() {
            let profile = production_profile(name, &base).unwrap();
            let built = VaultSnapshot::build(&profile).unwrap();
            let again = VaultSnapshot::build(&profile).unwrap();
            assert_eq!(built.id(), again.id());
            for note in &built.notes {
                let leaf = note.reference.rsplit('/').next().unwrap();
                assert!(!is_machinery(leaf), "{name} admitted {}", note.reference);
                for pattern in &built.profile().exclude {
                    assert!(!matches_pattern(&note.reference, pattern), "{name} admitted {}", note.reference);
                }
            }
            println!("SMOKE {name} notes={} id={}", built.note_count(), built.id());
        }
    }

    /// Spec test: a note under a withheld path is not admitted to the source,
    /// so retrieval for it returns nothing; with nothing withheld it returns
    /// the note. A link into withheld lore is not followed either.
    #[tokio::test]
    async fn withheld_lore_is_not_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(root, "Worldbuilding/Post-Elysium/Aether.md", "The aether answers espers.
");
        write(root, "Worldbuilding/Pre-Elysium/Collapse.md", "The grid fails. See [[Aether]].
");
        let built = snapshot(root);

        let withheld = VaultEvidenceSource::from_snapshot(&built, "", &["Worldbuilding/Post-Elysium"]).unwrap();
        assert!(withheld.retrieve(&query(&["Aether"])).await.unwrap().is_empty());
        let collapse = withheld.retrieve(&query(&["Collapse"])).await.unwrap();
        assert!(collapse.iter().all(|receipt| !receipt.reference.as_str().contains("Post-Elysium")));

        let open = VaultEvidenceSource::from_snapshot(&built, "", &[]).unwrap();
        assert_eq!(
            open.retrieve(&query(&["Aether"])).await.unwrap()[0].reference,
            EvidenceRef::new("Worldbuilding/Post-Elysium/Aether.md")
        );
    }

    /// Spec test: every production vault offers at least one era, with unique
    /// kebab ids, a default that names one of them, and a description each.
    #[test]
    fn every_production_vault_has_a_coherent_era_table() {
        for name in production_vault_names() {
            let (eras, default) = production_eras(name).expect("a served vault has an era table");
            assert!(!eras.is_empty(), "{name}");
            assert!(eras.iter().any(|era| era.id == default), "{name} default {default}");
            let mut seen = std::collections::BTreeSet::new();
            for era in eras {
                assert!(seen.insert(era.id), "{name}: duplicate era {}", era.id);
                assert!(
                    !era.id.is_empty() && era.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                    "{name}: {} is not kebab",
                    era.id
                );
                assert!(!era.label.is_empty() && !era.description.is_empty(), "{name}/{}", era.id);
            }
        }
        assert!(production_eras("nowhere").is_none());
    }
}

