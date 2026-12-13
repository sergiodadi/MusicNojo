use std::path::Path;

use music_collector_export::{
    backup_database, build_delete_plan, build_edit_plan, build_plan, ensure_not_real_collection,
    is_music_collector_running, load_albums, open_readonly, open_writable, preview_add_album,
    resolve_db_path, set_cover, AddAlbumPreview, Album, AlbumFields, Connection,
    ManyToManyInputs, ManyToManyReplaceFlags, RoleInputs, RoleReplaceFlags,
};
use serde::Serialize;
use tauri::menu::{MenuBuilder, SubmenuBuilder};
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

/// Only collections produced by this exact Music Collector release are
/// known to match the schema this project's SQL targets — same rule
/// and same reasoning as BookNojo's own SUPPORTED_BKCP_VERSION.
const SUPPORTED_MUCP_VERSION: &str = "20.3.2";

/// The version shown to the user (header badge, "About MusicNojo"),
/// deliberately *not* `CARGO_PKG_VERSION` — Cargo.toml's version bumps on
/// every single internal commit, while this tracks the latest published
/// `.dmg` release tag instead, which is what the user actually downloaded.
/// Update this by hand whenever a new release is tagged/published.
const DISPLAY_VERSION: &str = "1.0.2";

/// Current UI language ("fr" or "en"), mirrored from the frontend's own
/// toggle (`app/src/app.js`'s `musicnojo_lang`, default "en") via
/// `set_ui_lang`. Exists so native, Rust-triggered dialogs (file pickers,
/// error alerts shown from native File-menu events) can match the app's
/// language instead of being stuck in whatever language they were
/// originally written in — same fix as BookNojo's own `UiLang`, applied
/// here 30/11/2026. Defaults to "en", matching `app.js`'s own default,
/// until the frontend's first call at boot.
struct UiLang(std::sync::Mutex<String>);

impl Default for UiLang {
    fn default() -> Self {
        Self(std::sync::Mutex::new("en".to_string()))
    }
}

#[tauri::command]
fn set_ui_lang(state: tauri::State<UiLang>, lang: String) {
    if lang == "fr" || lang == "en" {
        *state.0.lock().unwrap() = lang;
    }
}

fn ui_lang(app: &tauri::AppHandle) -> String {
    app.state::<UiLang>().0.lock().unwrap().clone()
}

/// Picks the French or English variant of a literal string written
/// directly in this file, based on the current `UiLang`. Deliberately
/// doesn't reach into the shared `music_collector_export` crate's own
/// error messages (used by `mc_add`'s CLI too, with no language-toggle
/// concept) — see `open_import_collection_dialog`'s pre-check for how
/// the one shared-crate message that used to leak through (the
/// "destination already exists" case) is now intercepted before it
/// gets there. Mirrors BookNojo's own `tr`.
fn tr(lang: &str, fr: &str, en: &str) -> String {
    if lang == "en" { en.to_string() } else { fr.to_string() }
}

/// Reads the Music Collector version that created a `.mucp` package,
/// from its own `preferences.plist` (key `kPreferencesApplicationVersion`).
/// Uses `plutil -extract ... raw` (a single key) rather than
/// `-convert json` (the whole document) — tried the latter first,
/// matching BookNojo's own `bkcp_version()`, but the real collection's
/// plist has some other key plutil can't represent in JSON at all
/// ("Invalid object in plist for JSON format"), which would have
/// broken the check on every real file; extracting just the one key
/// needed sidesteps that entirely. `None` covers both a missing
/// preferences.plist (e.g. the bundled sample-collection, which never
/// goes through this check — see `pick_collection`) and any read/parse
/// failure.
fn mucp_version(mucp_dir: &Path) -> Option<String> {
    let output = std::process::Command::new("plutil")
        .args(["-extract", "kPreferencesApplicationVersion", "raw", "-o", "-"])
        .arg(mucp_dir.join("preferences.plist"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8(output.stdout).ok()?;
    Some(version.trim().to_string())
}

/// Absolute path to the bundled fictional sample collection on the
/// developer's own machine (`cargo tauri dev`, `cargo test`) — see
/// `sample_collection_path` for why production code doesn't just use
/// this directly.
fn dev_sample_collection_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../sample-collection/MyCollection.mucp")
}

/// Path to the bundled fictional sample-collection, used when the user
/// hasn't opened a real collection yet. In the real, installed app this is
/// a Tauri resource bundled alongside the binary (declared in
/// `tauri.conf.json`'s `bundle.resources`), resolved at runtime via
/// `BaseDirectory::Resource` — **not** a path baked in at compile time via
/// `CARGO_MANIFEST_DIR`, which only ever resolved correctly on whichever
/// machine built the `.dmg` (the bug this function used to have: found
/// 13/12/2026, after MusicNojo had already been publicly distributed).
/// Falls back to the dev-tree path when the resource isn't present
/// (`cargo tauri dev` doesn't always copy resources, and unit tests have
/// no real resource directory at all).
fn sample_collection_path<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> std::path::PathBuf {
    app.path()
        .resolve("sample-collection/MyCollection.mucp", tauri::path::BaseDirectory::Resource)
        .ok()
        .filter(|p| p.exists())
        .unwrap_or_else(dev_sample_collection_path)
}

#[derive(serde::Serialize)]
struct AlbumsResponse {
    albums: Vec<Album>,
    /// Absolute path to this collection's Images/ folder, so the
    /// frontend can turn a bare cover filename into a full path before
    /// handing it to convertFileSrc. Not part of the shared library's
    /// Album type, which deliberately keeps just the filename (same
    /// shape mc_export's CSV/JSON already expose).
    images_dir: String,
    /// The actual collection path used — the frontend starts with no
    /// path (loads the bundled sample-collection by default) and must
    /// learn the real one to pass to add_album/edit_album/delete_album,
    /// which require a concrete path, not null.
    path: String,
}

/// Also grants the asset protocol (used for `convertFileSrc`-loaded
/// cover images) access to this collection's own Images/ folder — a
/// static scope in tauri.conf.json would have to name every possible
/// collection location in advance, which only works on the developer's
/// own machine. Granting it here, at the moment a collection is
/// actually opened, works for any location. Best-effort: a failure
/// here only means covers won't load, not that the collection itself
/// failed to open.
fn grant_asset_scope_for_collection<R: tauri::Runtime>(app: &tauri::AppHandle<R>, db_path: &Path) {
    if let Some(collection_dir) = db_path.parent() {
        let _ = app
            .asset_protocol_scope()
            .allow_directory(collection_dir.join("Images"), false);
    }
}

/// The bare path-resolution rule ("null means the bundled sample-
/// collection"), split out from list_albums so it's testable without a
/// Tauri AppHandle at all. Canonicalized (no leftover `..` segments,
/// e.g. the sample-collection path is built from CARGO_MANIFEST_DIR +
/// "../../sample-collection/...") — the asset-protocol scope granted
/// for cover images below must exactly match how the asset request's
/// path is represented, and an unresolved `..` is a real way for a
/// "same directory, different spelling" mismatch to silently fail that
/// check (found this: covers never rendered from the default
/// collection, with no error anywhere — a blocked asset load doesn't
/// throw in the frontend, it just never resolves the <img>).
fn resolve_collection_path<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    path: Option<String>,
) -> std::path::PathBuf {
    let resolved = path
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| sample_collection_path(app));
    resolved.canonicalize().unwrap_or(resolved)
}

/// The app's HTML shell has no build step to burn a version string into it,
/// so the frontend asks for it over IPC instead — same pattern as BookNojo's
/// own `app_version` command (which returns `CARGO_PKG_VERSION` directly;
/// this one returns `DISPLAY_VERSION` instead, see its own doc comment).
#[tauri::command]
fn app_version() -> String {
    DISPLAY_VERSION.to_string()
}

#[tauri::command]
fn list_albums(app: tauri::AppHandle, path: Option<String>) -> Result<AlbumsResponse, String> {
    let path = resolve_collection_path(&app, path);
    let db_path = resolve_db_path(&path);
    grant_asset_scope_for_collection(&app, &db_path);

    let conn = open_readonly(&path).map_err(|e| e.to_string())?;
    let albums = load_albums(&conn).map_err(|e| e.to_string())?;
    let images_dir = db_path
        .parent()
        .map(|p| p.join("Images").to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(AlbumsResponse {
        albums,
        images_dir,
        path: path.to_string_lossy().to_string(),
    })
}

/// Header button "Open Collection…" — opens the native macOS file picker,
/// restricted to an already-imported `.mnj` (mirrors BookNojo's own
/// Import/Open split, étapes 1-8 of its "base persistante interne" plan,
/// applied here 24/11/2026: a real Music Collector `.mucp` is now only
/// ever a one-shot *source* for "File > Import Collection…", never opened
/// directly here — see `open_import_collection_dialog`). Uses the dialog
/// plugin's async callback form, not `blocking_pick_file()` — that one
/// blocks the calling thread waiting on the native panel, which on macOS
/// must run on the main thread; called from a Tauri command (off the main
/// thread) this deadlocks instead of returning. `pick_file`, not
/// `pick_folder`: `pick_file` with an extension filter lets a `.mnj`
/// package be selected as a single atomic item rather than navigated
/// into, the same way it already did for `.mucp` before this split (no
/// declared macOS document type needed for this — same finding BookNojo's
/// own rename from `.col` made explicit). No Music Collector version
/// check needed any more on this path — that only ever applied to a raw
/// `.mucp`, which this picker can no longer select at all. There is no
/// native file-picker API to show a conditional "empty folder" hint, so
/// the dialog's own title doubles as the help message when no `.mnj`
/// exists yet — shown every time, not just when it's actually empty.
#[tauri::command]
fn pick_collection(app: tauri::AppHandle) {
    let lang = ui_lang(&app);
    app.dialog()
        .file()
        .set_title(tr(
            &lang,
            "Ouvrir une collection MusicNojo (.mnj) — pas encore de .mnj ? Utilisez d'abord File > Import Collection…",
            "Open a MusicNojo collection (.mnj) — no .mnj yet? Use File > Import Collection… first",
        ))
        .add_filter("MusicNojo collection", &["mnj"])
        .pick_file(move |file| {
            let Some(file) = file else { return };
            let _ = app.emit("collection-picked", file.to_string());
        });
}

/// Payload for the `collection-imported` event — a brand-new `.mnj` was
/// just bootstrapped from a `.mucp` (see `open_import_collection_dialog`).
/// `album_count` lets the frontend show an import summary without a
/// second round trip to count anything itself.
#[derive(Serialize, Clone)]
struct CollectionImported {
    path: String,
    album_count: i64,
}

/// Small one-button error dialog, factored out because
/// `open_import_collection_dialog` below has three distinct failure
/// points (unsupported/unverifiable Music Collector version, destination
/// already existing, the copy itself failing) that would otherwise
/// repeat the same `app.dialog()....show(|_| {})` boilerplate three
/// times. Mirrors BookNojo's own `show_error_dialog`.
fn show_error_dialog(app: &tauri::AppHandle, title: &str, message: impl Into<String>) {
    app.dialog().message(message.into()).title(title).kind(MessageDialogKind::Error).show(|_| {});
}

/// "File > Import Collection…" — the native macOS menu's own entry
/// point (deliberately *not* in the app's own header/menu: imports are
/// rare, a native-menu-only place suits them, per Serge — same choice as
/// BookNojo). Distinct from "Open Collection…" (the header button,
/// `pick_collection`): Import only ever takes a real Music Collector
/// `.mucp` as source — the picker is filtered accordingly (no `.mnj`
/// here; re-importing an already-MusicNojo database makes no sense) —
/// checks its Music Collector version exactly like the combined picker
/// used to, then bootstraps a brand-new, independent `.mnj` at the fixed
/// location `default_mnj_destination` computes
/// (`~/Documents/MusicNojo/<name>.mnj`) via the shared
/// `import_collection_to`. The source `.mucp` is only ever read — this
/// is a one-shot copy, never a live link.
fn open_import_collection_dialog(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    let lang = ui_lang(app);
    app.dialog()
        .file()
        .set_title(tr(
            &lang,
            "Importer une collection Music Collector (.mucp)",
            "Import a Music Collector collection (.mucp)",
        ))
        .add_filter("Music Collector collection", &["mucp"])
        .pick_file(move |file| {
            let Some(path) = file else { return };
            let Some(source) = path.as_path() else { return };

            match mucp_version(source) {
                Some(version) if version == SUPPORTED_MUCP_VERSION => {}
                Some(version) => {
                    show_error_dialog(
                        &app_handle,
                        &tr(&lang, "Version non prise en charge", "Unsupported version"),
                        tr(
                            &lang,
                            &format!(
                                "Cette collection a été créée avec Music Collector {version}. \
                                 Seule la version {SUPPORTED_MUCP_VERSION} est prise en charge \
                                 pour l'import — import annulé."
                            ),
                            &format!(
                                "This collection was created with Music Collector {version}. \
                                 Only version {SUPPORTED_MUCP_VERSION} is supported for import \
                                 — import cancelled."
                            ),
                        ),
                    );
                    return;
                }
                None => {
                    show_error_dialog(
                        &app_handle,
                        &tr(&lang, "Version non vérifiable", "Version could not be verified"),
                        tr(
                            &lang,
                            "Impossible de déterminer la version de Music Collector utilisée \
                             pour cette collection — import annulé par précaution.",
                            "Could not determine which Music Collector version created this \
                             collection — import cancelled as a precaution.",
                        ),
                    );
                    return;
                }
            }

            let dest = match music_collector_export::default_mnj_destination(source) {
                Ok(dest) => dest,
                Err(e) => {
                    show_error_dialog(
                        &app_handle,
                        &tr(&lang, "Import impossible", "Import failed"),
                        format!("{e:#}"),
                    );
                    return;
                }
            };

            // Pre-checked here, same as `mc_add import`'s CLI — the shared
            // `import_collection_to` only has a French-only safety-net
            // message for this case, with no notion of the frontend's
            // language toggle. Checking first lets this dialog show the
            // real bilingual explanation instead. Mirrors BookNojo's own
            // fix for the same gap.
            if dest.exists() {
                show_error_dialog(
                    &app_handle,
                    &tr(&lang, "Import impossible", "Import failed"),
                    tr(
                        &lang,
                        &format!(
                            "{} existe déjà — l'import ne sert qu'à amorcer une nouvelle base, \
                             une seule fois, pour ne jamais en écraser une existante. Pour \
                             refaire un import à cet emplacement : quittez MusicNojo, renommez \
                             ou déplacez ce dossier, puis relancez File > Import Collection… \
                             (ou, pour une collection distincte en plus de celle-ci, choisissez \
                             un fichier source .mucp portant un autre nom).",
                            dest.display()
                        ),
                        &format!(
                            "{} already exists — import only ever bootstraps a brand-new \
                             database, once, never to overwrite an existing one. To re-import \
                             at this location: quit MusicNojo, rename or move this folder, then \
                             redo File > Import Collection… (or, for a separate collection \
                             alongside this one, pick a source .mucp file with a different \
                             name).",
                            dest.display()
                        ),
                    ),
                );
                return;
            }

            match music_collector_export::import_collection_to(source, &dest) {
                Ok(outcome) => {
                    let _ = app_handle.emit(
                        "collection-imported",
                        CollectionImported {
                            path: outcome.dest.to_string_lossy().to_string(),
                            album_count: outcome.album_count,
                        },
                    );
                }
                Err(e) => {
                    show_error_dialog(
                        &app_handle,
                        &tr(&lang, "Import impossible", "Import failed"),
                        format!("{e:#}"),
                    );
                }
            }
        });
}

/// Native picker for a cover image, same async-callback shape as
/// `pick_collection` (and for the same reason — a blocking pick from a
/// command deadlocks). `set_cover` already does its own real-collection
/// refusal and backup internally (see its own doc comment), so this
/// calls it directly rather than going through `open_for_write` — same
/// pattern `mc_add set-cover`'s CLI already uses. Only the front cover
/// is offered here: the entry point is the stats panel's "no cover"
/// list, which only cares about the front cover albums are missing.
/// Result goes back as an event (not the command's return value) since
/// the picker is asynchronous; `cover-set-error`'s payload is the plain
/// error string Tauri's IPC can carry.
#[tauri::command]
fn pick_and_set_cover(app: tauri::AppHandle, path: String, id: i64) {
    let lang = ui_lang(&app);
    app.dialog()
        .file()
        .set_title(tr(&lang, "Choisir une image de jaquette", "Choose a cover image"))
        .add_filter("Image", &["jpg", "jpeg", "png", "gif", "bmp"])
        .pick_file(move |file| {
            let Some(file) = file else { return };
            let Some(local_path) = file.as_path() else { return };
            match set_cover(Path::new(&path), id, Some(local_path), None, false) {
                Ok(()) => {
                    let _ = app.emit("cover-set", id);
                }
                Err(e) => {
                    let _ = app.emit("cover-set-error", e.to_string());
                }
            }
        });
}

/// Native picker for a cover image at add-time, before the album (and
/// its `Z_PK`) even exists yet — same async-callback shape as
/// `pick_and_set_cover`, but the result goes back via `add-cover-picked`
/// instead of writing anything itself, since there's no album id to
/// attach the cover to until the add form is actually submitted.
/// Mirrors BookNojo's `pick_cover_for_new_book`.
#[tauri::command]
fn pick_cover_for_new_album(app: tauri::AppHandle) {
    let lang = ui_lang(&app);
    app.dialog()
        .file()
        .set_title(tr(&lang, "Choisir une image de jaquette", "Choose a cover image"))
        .add_filter("Image", &["jpg", "jpeg", "png", "gif", "bmp"])
        .pick_file(move |file| {
            let Some(file) = file else { return };
            let Some(local_path) = file.as_path() else { return };
            let _ = app.emit("add-cover-picked", local_path.to_string_lossy().to_string());
        });
}

/// "Recherche en ligne" — interroge les 3 sources gratuites (iTunes,
/// MusicBrainz, Deezer) **en parallèle**, un thread par source :
/// `reqwest::blocking` est volontairement synchrone (voir
/// `project/src/online_search.rs`), donc le parallélisme vient d'ici, pas
/// d'async/tokio. Chaque source est indépendante — un échec réseau, un
/// timeout ou même un panic d'une seule source (`JoinHandle::join`
/// renvoyant `Err`) n'empêche jamais les 2 autres de répondre. Les
/// résultats des 3 sources sont concaténés, chacun portant déjà son propre
/// champ `source` — pas de fusion, le frontend groupe par source à
/// l'affichage. Porté depuis `search_book_online` de BookNojo.
#[tauri::command]
fn search_album_online(query: String) -> Vec<music_collector_export::online_search::AlbumSearchResult> {
    let itunes = std::thread::spawn({
        let query = query.clone();
        move || music_collector_export::online_search::search_itunes_album(&query)
    });
    let musicbrainz = std::thread::spawn({
        let query = query.clone();
        move || music_collector_export::online_search::search_musicbrainz_album(&query)
    });
    let deezer = std::thread::spawn(move || music_collector_export::online_search::search_deezer_album(&query));

    let mut results = Vec::new();
    for handle in [itunes, musicbrainz, deezer] {
        if let Ok(Ok(mut source_results)) = handle.join() {
            results.append(&mut source_results);
        }
    }
    results
}

/// Thin wrapper around `online_search::download_cover_to_temp_file` —
/// `reqwest` is already a dependency of the shared crate, not of this one.
#[tauri::command]
fn download_online_cover(url: String) -> Result<String, String> {
    music_collector_export::online_search::download_cover_to_temp_file(&url)
}

/// Shared by add/edit/delete: refuses the real collection (same rule as
/// the CLI's ensure_not_real_collection — no override reachable from
/// the GUI, unlike bc_add's CLI which at least requires an explicit
/// flag), backs up, opens a writable connection.
fn open_for_write(path: &str) -> Result<Connection, String> {
    let db_path = resolve_db_path(Path::new(path));
    ensure_not_real_collection(&db_path).map_err(|e| e.to_string())?;
    if is_music_collector_running().map_err(|e| e.to_string())? {
        return Err("Music Collector est actuellement lancé — fermez l'application avant d'écrire.".to_string());
    }
    backup_database(&db_path).map_err(|e| e.to_string())?;
    open_writable(&db_path).map_err(|e| e.to_string())
}

/// Read-only half of the "Add Album" flow, called before `add_album`
/// actually writes anything — lets the form show which artists/genres/
/// etc. would be newly created, same purpose as BookNojo's own
/// `prepare_add_book`.
#[tauri::command]
fn prepare_add_album(
    path: String,
    title: String,
    roles: RoleInputs,
    many: ManyToManyInputs,
    fields: AlbumFields,
) -> Result<AddAlbumPreview, String> {
    let db_path = resolve_db_path(Path::new(&path));
    let conn = open_readonly(&db_path).map_err(|e| e.to_string())?;
    preview_add_album(&conn, &title, &roles, &many, &fields).map_err(|e| e.to_string())
}

/// `cover_path` (optional) comes from the "Choose an image…" button in
/// the Add form (see `pick_cover_for_new_album`): once the album is
/// created and its `Z_PK` known (returned by `build_plan`), the cover is
/// set via `set_cover` — a 2nd, independent write, not the same
/// transaction as the add. If it fails, the album is still added
/// (recoverable later via the Statistics panel's "no cover" list); the
/// returned message notes it either way. Mirrors BookNojo's
/// `commit_add_book` for the same reason.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
fn add_album(
    path: String,
    title: String,
    roles: RoleInputs,
    many: ManyToManyInputs,
    fields: AlbumFields,
    tracks: Vec<String>,
    cover_path: Option<String>,
) -> Result<String, String> {
    let conn = open_for_write(&path)?;
    let (plan, album_id) = build_plan(&conn, &title, &roles, &many, &fields, &tracks).map_err(|e| e.to_string())?;
    conn.execute_batch(&plan).map_err(|e| e.to_string())?;
    let Some(cover_path) = cover_path else {
        return Ok("Album ajouté.".to_string());
    };
    let db_path = resolve_db_path(Path::new(&path));
    match set_cover(&db_path, album_id, Some(Path::new(&cover_path)), None, false) {
        Ok(()) => Ok("Album ajouté avec sa couverture.".to_string()),
        Err(e) => Ok(format!(
            "Album ajouté, mais la couverture n'a pas pu être enregistrée ({e:#})."
        )),
    }
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
fn edit_album(
    path: String,
    id: i64,
    title: Option<String>,
    fields: AlbumFields,
    replace: RoleReplaceFlags,
    roles: RoleInputs,
    replace_many: ManyToManyReplaceFlags,
    many: ManyToManyInputs,
) -> Result<(), String> {
    let conn = open_for_write(&path)?;
    let plan = build_edit_plan(
        &conn,
        id,
        title.as_deref(),
        &fields,
        &replace,
        &roles,
        &replace_many,
        &many,
    )
    .map_err(|e| e.to_string())?;
    conn.execute_batch(&plan).map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_album(path: String, id: i64) -> Result<(), String> {
    let conn = open_for_write(&path)?;
    let plan = build_delete_plan(&conn, id).map_err(|e| e.to_string())?;
    conn.execute_batch(&plan).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bundled sample-collection has no preferences.plist at all
    /// (it was never written by the real Music Collector app) — this
    /// is exactly why the version check lives in
    /// `open_import_collection_dialog` only, never on the path the
    /// sample-collection loads through.
    #[test]
    fn mucp_version_is_none_without_a_preferences_plist() {
        assert_eq!(mucp_version(&dev_sample_collection_path()), None);
    }

    /// `default_mnj_destination` reads the global `HOME` env var — any
    /// test mutating it must serialize against every other test doing
    /// the same, in this crate's own test binary (same precaution
    /// BookNojo's own equivalent test needed after a real race was
    /// caught there — see that project's `HOME_ENV_LOCK`).
    static HOME_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn testdata_mucp() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/MyCollection.mucp")
    }

    /// `testdata/` is gitignored/personal (unlike `sample-collection/`) —
    /// skipped where absent, same convention the shared crate's own
    /// `testdata`-dependent tests already use.
    #[test]
    fn mucp_version_reads_the_supported_version_from_the_real_fixture() {
        let source = testdata_mucp();
        if !source.exists() {
            eprintln!("testdata/MyCollection.mucp absent (copie personnelle, non committée) — test ignoré");
            return;
        }
        assert_eq!(mucp_version(&source), Some(SUPPORTED_MUCP_VERSION.to_string()));
    }

    /// Replays, outside of any dialog callback, exactly the sequence
    /// "File > Import Collection…" runs once a `.mucp` has been picked
    /// (`open_import_collection_dialog`'s body): version check, then
    /// `default_mnj_destination`, then `import_collection_to`. The
    /// dialog itself (native file picker) can't be driven from a test —
    /// mirrors BookNojo's own equivalent test exactly.
    #[test]
    fn the_full_import_chain_bootstraps_an_mnj_at_the_fixed_destination() {
        let source = testdata_mucp();
        if !source.exists() {
            eprintln!("testdata/MyCollection.mucp absent (copie personnelle, non committée) — test ignoré");
            return;
        }
        let _guard = HOME_ENV_LOCK.lock().unwrap();
        let fake_home = std::env::temp_dir().join("musicnojo_full_import_chain_test_home");
        let _ = std::fs::remove_dir_all(&fake_home);
        std::fs::create_dir_all(&fake_home).unwrap();
        let previous_home = std::env::var("HOME").ok();
        unsafe { std::env::set_var("HOME", &fake_home) };

        let version = mucp_version(&source);
        assert_eq!(version, Some(SUPPORTED_MUCP_VERSION.to_string()), "fixture must still match the supported version");

        let dest = music_collector_export::default_mnj_destination(&source).expect("dest computation must succeed");
        assert_eq!(dest, fake_home.join("Documents/MusicNojo/MyCollection.mnj"));

        let outcome = music_collector_export::import_collection_to(&source, &dest).expect("import must succeed");
        assert!(outcome.album_count > 0);
        assert!(dest.join("Music_data").is_file());
        assert!(dest.join("Images").is_dir());

        match previous_home {
            Some(home) => unsafe { std::env::set_var("HOME", home) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&fake_home);
    }

    fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let dst_path = dst.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_dir(&entry.path(), &dst_path)?;
            } else {
                std::fs::copy(entry.path(), &dst_path)?;
            }
        }
        Ok(())
    }

    /// Reproduces the exact bug the user hit: on first load the
    /// frontend calls list_albums with path=null (meaning "use the
    /// bundled sample-collection"). Before the fix, AlbumsResponse had
    /// no `path` field, so the frontend kept `currentPath = null` and
    /// later calls to add_album (which requires a concrete String)
    /// failed IPC deserialization of that null. This only checks that
    /// list_albums(None) now echoes back a real, non-empty, existing
    /// path — it never writes to the committed sample-collection/, to
    /// avoid mutating a tracked fixture from a test run.
    #[test]
    fn list_albums_with_no_path_returns_a_usable_path() {
        let app = tauri::test::mock_app();
        let resolved = resolve_collection_path(app.handle(), None);
        assert!(resolved.exists());
        assert_eq!(resolved, dev_sample_collection_path().canonicalize().unwrap());
        // No leftover ".." segments — see resolve_collection_path's doc
        // comment for why this specifically matters (asset-protocol
        // scope matching, not just cosmetic).
        assert!(!resolved.to_string_lossy().contains(".."));

        // The resolved path must round-trip through load_albums the
        // same way list_albums itself does.
        let conn = open_readonly(&resolved).unwrap();
        assert!(!load_albums(&conn).unwrap().is_empty());
    }

    /// Exercises add_album/edit_album/delete_album exactly as the IPC
    /// layer would call them (same functions, just invoked directly
    /// instead of through invoke()) against a disposable scratch copy —
    /// never the shared testdata/testdata-rw fixtures or the real file.
    #[test]
    fn add_edit_delete_round_trip_via_app_commands() {
        let source = std::path::Path::new("../../sample-collection/MyCollection.mucp");
        if !source.exists() {
            eprintln!("sample-collection/ absente — test ignoré");
            return;
        }

        let scratch = std::env::temp_dir().join(format!(
            "musicnojo_app_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        copy_dir(source, &scratch).unwrap();
        let path = scratch.to_string_lossy().to_string();

        let mut roles = RoleInputs::default();
        roles.artist = vec!["App Test Artist".to_string()];
        let mut many = ManyToManyInputs::default();
        many.genre = vec!["App Test Genre".to_string()];
        let fields = AlbumFields::default();

        add_album(
            path.clone(),
            "App Test Album".to_string(),
            roles,
            many,
            fields,
            vec!["Track One".to_string()],
            None,
        )
        .unwrap();

        let conn = open_readonly(&scratch).unwrap();
        let albums = load_albums(&conn).unwrap();
        let added = albums.iter().find(|a| a.title == "App Test Album").unwrap();
        assert_eq!(added.artists, vec!["App Test Artist".to_string()]);
        let id = added.id;
        drop(conn);

        edit_album(
            path.clone(),
            id,
            Some("App Test Album (renamed)".to_string()),
            AlbumFields::default(),
            RoleReplaceFlags::default(),
            RoleInputs::default(),
            ManyToManyReplaceFlags::default(),
            ManyToManyInputs::default(),
        )
        .unwrap();

        let conn = open_readonly(&scratch).unwrap();
        let albums = load_albums(&conn).unwrap();
        let renamed = albums.iter().find(|a| a.id == id).unwrap();
        assert_eq!(renamed.title, "App Test Album (renamed)");
        // replace flags were all false/default, so the artist survives the edit.
        assert_eq!(renamed.artists, vec!["App Test Artist".to_string()]);
        drop(conn);

        delete_album(path.clone(), id).unwrap();
        let conn = open_readonly(&scratch).unwrap();
        let albums = load_albums(&conn).unwrap();
        assert!(!albums.iter().any(|a| a.id == id));

        // A backup must have been made for each of the 3 writes above.
        let backups = std::fs::read_dir(scratch.join("backups")).unwrap().count();
        assert_eq!(backups, 3);

        let _ = std::fs::remove_dir_all(&scratch);
    }
}

/// "MusicNojo Help > User Guide" — opens a real help window (a bundled,
/// bilingual, self-contained `help.html`: no Tauri API calls from inside
/// it, so no capability grant needed) instead of the plain name+version
/// dialog this used to show, which only duplicated the real native About
/// panel. Reuses the existing window if already open instead of opening
/// a second one. Same fix as BookNojo's own `show_help_window`.
fn show_help_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("help") {
        let _ = win.set_focus();
        return;
    }
    let _ = tauri::WebviewWindowBuilder::new(app, "help", tauri::WebviewUrl::App("help.html".into()))
        .title("MusicNojo Help")
        .inner_size(680.0, 820.0)
        .resizable(true)
        .build();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// Native macOS menu bar — same shape as BookNojo's own `build_menu`.
fn build_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    #[cfg(target_os = "macos")]
    let app_menu = SubmenuBuilder::new(app, "MusicNojo")
        .about(Some(tauri::menu::AboutMetadata {
            // Overrides the bundle's own CFBundleShortVersionString/
            // CFBundleVersion (still `CARGO_PKG_VERSION`/Cargo.toml's
            // per-commit dev version) with DISPLAY_VERSION, same reasoning
            // as the custom "About MusicNojo" dialog below.
            version: Some(DISPLAY_VERSION.to_string()),
            short_version: Some(DISPLAY_VERSION.to_string()),
            ..Default::default()
        }))
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;

    let file_menu = SubmenuBuilder::new(app, "File")
        .text("import_collection", "Import Collection…")
        .separator()
        .close_window()
        .build()?;

    let edit_menu = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;

    let window_menu = SubmenuBuilder::new(app, "Window")
        .minimize()
        .separator()
        .close_window()
        .build()?;

    // A submenu titled exactly "Help" is swallowed entirely by macOS/
    // Tauri in this Tauri version — "MusicNojo Help" sidesteps it,
    // same finding/workaround as BookNojo's own menu. "User Guide" used
    // to be "About MusicNojo", a bare name+version dialog duplicating
    // the real native About panel (the app_menu's own `.about(...)`) —
    // found by Serge comparing the two, same fix as BookNojo's. Now
    // opens a real help window instead (see show_help_window).
    let help_menu = SubmenuBuilder::new(app, "MusicNojo Help")
        .text("show_help", "User Guide")
        .build()?;

    let mut builder = MenuBuilder::new(app);
    #[cfg(target_os = "macos")]
    {
        builder = builder.item(&app_menu);
    }
    builder
        .item(&file_menu)
        .item(&edit_menu)
        .item(&window_menu)
        .item(&help_menu)
        .build()
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(UiLang::default())
        .invoke_handler(tauri::generate_handler![
            app_version,
            list_albums,
            pick_collection,
            pick_and_set_cover,
            pick_cover_for_new_album,
            search_album_online,
            download_online_cover,
            prepare_add_album,
            add_album,
            edit_album,
            delete_album,
            set_ui_lang,
        ])
        .setup(|app| {
            let menu = build_menu(app.handle())?;
            app.set_menu(menu)?;
            Ok(())
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            "import_collection" => open_import_collection_dialog(app),
            "show_help" => show_help_window(app),
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while building tauri application");
}
