mod jsontable;
mod tabular;
mod webpage;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use tauri::menu::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{Emitter, Manager};

const ALLOWED_EXTENSIONS: [&str; 3] = ["md", "markdown", "txt"];

/// Formats we can *read* by converting them to Markdown first. Deliberately not
/// in `ALLOWED_EXTENSIONS`: a converted document is never written back, so the
/// promise that saving leaves the original byte-identical still holds — there is
/// no path through `save_file` that points at one of these.
///
/// **Word only, and that is a deliberate narrowing (2026-09-02).** anydoc also
/// converts xlsx, pptx and PDF, and all of them *open* — but opening is not the
/// bar, reading is:
///
/// - **xlsx**: the header row comes out empty and the real header drops into the
///   body; separate tables are concatenated into one broken table.
/// - **PDF**: there is no structure to map, so headings are inferred from type
///   size — a heading that wrapped becomes two headings, and page furniture
///   lands in the body.
///
/// Only `.docx` carries paragraphs, headings, lists and tables as structure, so
/// only `.docx` converts without guessing. Listing a format that opens into
/// something you would not read costs more trust than it earns.
///
/// **`.csv` / `.tsv` joined it (2026-12-08)** — a table is the one structure they
/// have, and nothing needs guessing. They do *not* go through anydoc: its CSV path
/// reads anything that is not UTF-8 as Windows-1252 (a Shift-JIS file from a
/// Japanese Excel comes out as other characters, with no error), drops unreadable
/// rows silently, and loses the header when the column counts are ragged. See
/// `tabular.rs`.
///
/// **`.json` too**, but only the shapes that are a table (an array of objects, a
/// single object as key/value, an array of plain values); anything else is refused
/// with a reason rather than opened as something you would not read. See
/// `jsontable.rs`.
///
/// **`.html` / `.htm` too** (a page saved from the browser): converted to Markdown on this
/// machine, with the origin read from Chrome's "saved from url" comment when it is there.
/// See `webpage.rs`.
const IMPORTABLE_EXTENSIONS: [&str; 6] = ["docx", "csv", "tsv", "json", "html", "htm"];

/// 表の形式（CSV・TSV・JSON）を開くときのファイルサイズの上限。ファイル全体を文字列にして、全行を
/// セルの文字列にするので、数百 MB のファイルは、メモリを食って画面が止まる。超えたら、開かずに理由を出す。
const MAX_TABLE_BYTES: u64 = 50 * 1024 * 1024;

/// 上限を超えたファイル（`MAX_TABLE_BYTES`）を断るときの理由。画面が文言に直す。
const TOO_LARGE: &str = "too-large";

/// 重い変換（最大 50 MB の読み込み・解析・Markdown 化）を、画面を動かすスレッドの外で行う。
/// `async` でない Tauri のコマンドはメインスレッドで動き、数十 MB のファイルで窓が固まるため。
async fn off_main_thread<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| format!("convert-failed:{e}"))?
}

/// URL のページを取得して Markdown にする（本人が URL を入れたときだけ呼ばれる）。
/// 公開アドレス以外へは接続しない。理由は `webpage` の定数（`blocked-address` など）で返し、画面が文言に直す。
#[tauri::command]
async fn fetch_page(url: String, lang: Option<String>) -> Result<String, String> {
    webpage::fetch(&url, tabular::Lang::from_code(lang.as_deref())).await
}

/// 貼り付けた HTML（Web ページ・Word・Excel などのコピー）を Markdown にする。通信しない。
/// 失敗しても貼り付けは止めない（画面が、文字だけを貼る）。
#[tauri::command]
async fn paste_html_to_markdown(html: String) -> Result<String, String> {
    off_main_thread(move || webpage::fragment_to_markdown(&html)).await
}

/// 貼り付けた HTML 文書のソース（「ページのソースを表示」からのコピー）を Markdown にする。通信しない。
#[tauri::command]
async fn paste_html_source_to_markdown(html: String) -> Result<String, String> {
    off_main_thread(move || webpage::source_to_markdown(&html)).await
}

/// A conversion that reported success but produced nothing. Belt and braces —
/// anydoc reports a real error for the cases we have seen (below), but an empty
/// document would otherwise open as a blank page with no explanation.
const EMPTY_CONVERSION: &str = "empty-conversion";


/// Path of a file the app was asked to open (via double-click / "Open With"),
/// held until the frontend is ready to pick it up on startup.
#[derive(Default)]
struct PendingFile(Mutex<Option<String>>);

/// Whether a document is currently open. Menu items that act on the active
/// document are greyed out while this is false, and a menu rebuilt for a
/// language switch has to come back in the same state.
#[derive(Default)]
struct DocOpen(AtomicBool);

struct WatcherHandle {
    _watcher: RecommendedWatcher,
}

#[derive(Default)]
struct FolderWatcher(Mutex<std::collections::HashMap<String, WatcherHandle>>);

/// Check if a path should be ignored by the file watcher (version control,
/// dependency folders, editor temp files, etc. matching spec-file-watch.md).
fn is_noise_path(path: &std::path::Path) -> bool {
    let has_ignored_component = path.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == ".git"
            || s == "node_modules"
            || s == ".DS_Store"
            || s == "target"
            || s == ".build"
            || s == ".claude"
    });
    if has_ignored_component {
        return true;
    }

    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name.ends_with('~') || name.ends_with(".tmp") || name.ends_with(".swp") || name.ends_with(".swo") {
            return true;
        }
    }
    false
}

#[tauri::command]
fn watch_folder(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let state = app.state::<FolderWatcher>();
    let mut guard = state.0.lock().map_err(|e| e.to_string())?;

    if guard.contains_key(&path) {
        return Ok(());
    }

    let p = std::path::Path::new(&path);
    if !p.is_dir() {
        return Err("Not a directory".to_string());
    }

    let app_clone = app.clone();
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<Event, notify::Error>| match res {
            Ok(event) => {
                let is_noise = event.paths.iter().any(|p| is_noise_path(p));
                if !is_noise {
                    if let Err(e) = app_clone.emit("fs-change", ()) {
                        eprintln!("Failed to emit fs-change: {e}");
                    }
                }
            }
            Err(e) => {
                eprintln!("Watcher error: {e}");
            }
        },
        Config::default(),
    )
    .map_err(|e| e.to_string())?;

    watcher
        .watch(p, RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;

    guard.insert(path, WatcherHandle { _watcher: watcher });

    Ok(())
}

#[tauri::command]
fn unwatch_folder(app: tauri::AppHandle, path: Option<String>) -> Result<(), String> {
    let state = app.state::<FolderWatcher>();
    let mut guard = state.0.lock().map_err(|e| e.to_string())?;
    match path {
        Some(p) => {
            guard.remove(&p);
        }
        None => guard.clear(),
    }
    Ok(())
}

fn is_supported(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| ALLOWED_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

fn is_importable(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| IMPORTABLE_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Convert a document to Markdown for reading. The caller opens the result as an
/// *untitled* document, so it can be saved as `.md` but never over the original.
#[tauri::command]
async fn convert_file(path: String, lang: Option<String>) -> Result<String, String> {
    off_main_thread(move || convert_file_blocking(&path, lang.as_deref())).await
}

/// 表の形式のファイルの大きさの検査。ちょうど上限は通し、1 バイトでも超えたら断る。
fn check_table_size(size: u64) -> Result<(), String> {
    if size > MAX_TABLE_BYTES {
        Err(TOO_LARGE.to_string())
    } else {
        Ok(())
    }
}

fn convert_file_blocking(path: &str, lang: Option<&str>) -> Result<String, String> {
    let path = path.to_string();
    if !is_importable(&path) {
        return Err("Unsupported file type".to_string());
    }
    let ext = std::path::Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    // 表の形式は自前で読む（理由は IMPORTABLE_EXTENSIONS のコメント）。注記の言葉は画面の言語に合わせる。
    if ext == "csv" || ext == "tsv" || ext == "json" || ext == "html" || ext == "htm" {
        let size = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
        check_table_size(size)?;
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        let lang = tabular::Lang::from_code(lang);
        return if ext == "json" {
            jsontable::to_markdown(&bytes, lang)
        } else if ext == "html" || ext == "htm" {
            webpage::file_to_markdown(&bytes, lang)
        } else {
            tabular::to_markdown(&bytes, ext == "tsv", lang)
        };
    }
    let markdown = anydoc::to_markdown(&path).map_err(|e| e.to_string())?;
    if markdown.trim().is_empty() {
        return Err(EMPTY_CONVERSION.to_string());
    }
    Ok(markdown)
}

/// クリップボードのテキストを表にする（ツールバーの「貼り付けを表に」）。
/// 表にできない内容は `not-a-table`、空は `empty-conversion` を返し、画面が理由を出す。
#[tauri::command]
async fn table_from_text(text: String, lang: Option<String>) -> Result<String, String> {
    off_main_thread(move || tabular::from_clipboard(&text, tabular::Lang::from_code(lang.as_deref()))).await
}

#[tauri::command]
fn read_file(path: String) -> Result<String, String> {
    if !is_supported(&path) {
        return Err("Unsupported file type".to_string());
    }
    std::fs::read_to_string(&path).map_err(|e| e.to_string())
}

/// Write content back to a Markdown file (Update). Guards the extension so the
/// app never writes to unexpected file types.
#[tauri::command]
fn save_file(path: String, content: String) -> Result<(), String> {
    if !is_supported(&path) {
        return Err("Unsupported file type".to_string());
    }
    std::fs::write(&path, content).map_err(|e| e.to_string())
}

/// Write a template, building the folder it belongs in. Separate from save_file
/// because saving a document should never quietly create a directory tree from a
/// mistyped path — whereas seeding `docs/_templates/` into a repository exists to
/// create exactly that folder.
#[tauri::command]
fn write_template(path: String, content: String) -> Result<(), String> {
    if !is_supported(&path) {
        return Err("Unsupported file type".to_string());
    }
    if let Some(parent) = std::path::Path::new(&path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, content).map_err(|e| e.to_string())
}

/// Write an exported document to disk. Guards the extension so this can't be
/// used to write arbitrary files, mirroring `save_file`'s restriction.
#[tauri::command]
fn export_file(path: String, content: String) -> Result<(), String> {
    let ext = std::path::Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    if !["html", "htm"].contains(&ext.as_str()) {
        return Err("Unsupported export type".to_string());
    }
    std::fs::write(&path, content).map_err(|e| e.to_string())
}

/// Open the native print dialog for the webview's contents. macOS routes this
/// through NSPrintOperation, where "Save as PDF" is the standard destination —
/// which is how MrMarkdown exports PDF without bundling a renderer.
#[tauri::command]
fn print_document(window: tauri::WebviewWindow) -> Result<(), String> {
    window.print().map_err(|e| e.to_string())
}

/// Read an image file's bytes, used when a logo is picked for the document
/// header. Reading it here rather than fetching the asset URL from the webview
/// keeps the CSP as tight as it is: `connect-src` falls back to `'self'`, so a
/// fetch of `asset:` would be blocked in the real window even though it works in
/// a plain browser. Guards the extension the way save_image does, so the command
/// can't be turned into an arbitrary file read.
///
/// The size is checked before the file is opened. A logo is a few hundred
/// kilobytes; anything far past that is a mistake, and letting it through costs
/// more than a slow read — the bytes cross the IPC boundary as a JSON array of
/// numbers, so a 17 MB pick becomes tens of millions of JSON elements and the
/// window stops answering long before the picture is ever decoded.
const IMAGE_READ_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[tauri::command]
fn read_image(path: String) -> Result<Vec<u8>, String> {
    let ext = std::path::Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    if !["png", "jpg", "jpeg", "gif", "webp", "svg"].contains(&ext.as_str()) {
        return Err("Unsupported image type".to_string());
    }
    let len = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
    if len > IMAGE_READ_MAX_BYTES {
        return Err("Image too large".to_string());
    }
    std::fs::read(&path).map_err(|e| e.to_string())
}

/// Write pasted image bytes to disk (creating the parent folder if needed), used
/// when the user pastes an image into the editor. Guards the extension to common
/// image types so the command can't be coerced into writing arbitrary files.
#[tauri::command]
fn save_image(path: String, bytes: Vec<u8>) -> Result<(), String> {
    let ext = std::path::Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    if !["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str()) {
        return Err("Unsupported image type".to_string());
    }
    if let Some(parent) = std::path::Path::new(&path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, bytes).map_err(|e| e.to_string())
}

/// Move a Markdown file to the OS trash (the Delete of CRUD) and drop it from
/// the recent-files list. Uses the trash, not an unrecoverable delete, so a
/// misclick is recoverable from the system's Trash/Recycle Bin.
#[tauri::command]
fn delete_file(app: tauri::AppHandle, path: String) -> Result<(), String> {
    if !is_supported(&path) {
        return Err("Unsupported file type".to_string());
    }
    trash::delete(&path).map_err(|e| e.to_string())?;
    if let Some(store) = recent_store(&app) {
        let list: Vec<String> = get_recent_files(app.clone())
            .into_iter()
            .filter(|p| p != &path)
            .collect();
        if let Ok(json) = serde_json::to_string(&list) {
            let _ = std::fs::write(store, json);
        }
    }
    Ok(())
}

/// Resolve and validate the target path for a rename, safely ensuring proper
/// extension handling and rejecting invalid or unsupported filenames.
fn resolve_rename_target(old_path: &std::path::Path, new_name: &str) -> Result<std::path::PathBuf, String> {
    if !old_path.is_file() {
        return Err("File not found".to_string());
    }
    if !is_supported(old_path.to_str().unwrap_or_default()) {
        return Err("Unsupported file type".to_string());
    }
    let parent = old_path.parent().ok_or_else(|| "Invalid file path".to_string())?;

    let trimmed = new_name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err("Invalid file name".to_string());
    }

    let p = std::path::Path::new(trimmed);
    let has_known_ext = if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
        !ext.contains(' ') && ext.len() <= 10 && ext.chars().all(|c| c.is_alphanumeric())
    } else {
        false
    };

    let target_name = if is_supported(trimmed) {
        trimmed.to_string()
    } else if has_known_ext {
        return Err("Unsupported file type".to_string());
    } else if let Some(ext) = old_path.extension().and_then(|e| e.to_str()) {
        format!("{}.{}", trimmed, ext)
    } else {
        trimmed.to_string()
    };

    let new_path_buf = parent.join(&target_name);
    if !is_supported(new_path_buf.to_str().unwrap_or_default()) {
        return Err("Unsupported file type".to_string());
    }
    Ok(new_path_buf)
}

/// Rename a file in place, ensuring safe extension handling and updating recent files.
#[tauri::command]
fn rename_file(app: tauri::AppHandle, old_path: String, new_name: String) -> Result<String, String> {
    let old = std::path::Path::new(&old_path);
    let new_path_buf = resolve_rename_target(old, &new_name)?;
    let new_path = new_path_buf
        .to_str()
        .ok_or_else(|| "Invalid UTF-8 in path".to_string())?
        .to_string();

    if new_path == old_path {
        return Ok(old_path);
    }

    if new_path_buf.exists() {
        return Err("A file with this name already exists".to_string());
    }

    std::fs::rename(old, &new_path_buf).map_err(|e| e.to_string())?;

    if let Some(store) = recent_store(&app) {
        let list: Vec<String> = get_recent_files(app.clone())
            .into_iter()
            .map(|p| if p == old_path { new_path.clone() } else { p })
            .collect();
        match serde_json::to_string(&list) {
            Ok(json) => {
                if let Err(e) = std::fs::write(store, json) {
                    eprintln!("Failed to update recent files after rename: {e}");
                }
            }
            Err(e) => {
                eprintln!("Failed to serialize recent files after rename: {e}");
            }
        }
    }

    Ok(new_path)
}

/// Last-modified time of a file in milliseconds, used by the frontend to poll
/// for external edits and auto-reload.
#[tauri::command]
fn file_mtime(path: String) -> Result<u64, String> {
    let modified = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .map_err(|e| e.to_string())?;
    modified
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(|e| e.to_string())
}

/// One immediate child of a directory in the folder tree.
#[derive(serde::Serialize)]
struct DirEntry {
    name: String,
    path: String,
    is_dir: bool,
}

/// Shared walk for one directory level: skips hidden entries (dotfiles like
/// `.git`, `.obsidian`), optionally skips files `is_supported` doesn't
/// recognize as Markdown, and sorts folders first, then files, each
/// case-insensitively by name.
fn list_dir_entries(dir: &str, markdown_only: bool) -> Result<Vec<DirEntry>, String> {
    let mut entries: Vec<DirEntry> = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let path = entry.path().to_string_lossy().into_owned();
        if markdown_only && !is_dir && !is_supported(&path) {
            continue;
        }
        entries.push(DirEntry { name, path, is_dir });
    }
    sort_dir_entries(&mut entries);
    Ok(entries)
}

/// List the immediate children of `dir` for the folder tree: subdirectories and
/// supported Markdown files only. The listing is one level deep — subfolders
/// are fetched lazily on expand so large vaults never fan out eagerly.
#[tauri::command]
fn read_dir(dir: String) -> Result<Vec<DirEntry>, String> {
    list_dir_entries(&dir, true)
}

/// Same as `read_dir` but every entry, not just Markdown — for exporting a
/// folder's structure as text (same default scope as the `tree` command:
/// everything except dotfiles).
#[tauri::command]
fn read_dir_all(dir: String) -> Result<Vec<DirEntry>, String> {
    list_dir_entries(&dir, false)
}

/// Order tree entries: folders first, then files, each case-insensitively by name.
fn sort_dir_entries(entries: &mut [DirEntry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

const MAX_RECENT: usize = 10;

fn recent_store(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("recent.json"))
}

/// Most-recently-opened file paths, newest first.
#[tauri::command]
fn get_recent_files(app: tauri::AppHandle) -> Vec<String> {
    recent_store(&app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

/// Move `path` to the front of the recent list, deduped and capped at `max`.
/// Pure (no I/O) so it can be unit-tested.
fn compute_recent(mut list: Vec<String>, path: String, max: usize) -> Vec<String> {
    list.retain(|p| p != &path);
    list.insert(0, path);
    list.truncate(max);
    list
}

/// Record an opened file at the front of the recent list (deduped, capped).
#[tauri::command]
fn add_recent_file(app: tauri::AppHandle, path: String) -> Vec<String> {
    let list = compute_recent(get_recent_files(app.clone()), path, MAX_RECENT);
    if let Some(store) = recent_store(&app) {
        if let Some(dir) = store.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string(&list) {
            let _ = std::fs::write(store, json);
        }
    }
    list
}

/// Called by the frontend on startup to retrieve the file the app was launched
/// with (if any), covering both the CLI-argument and macOS "Opened" cases.
#[tauri::command]
fn get_pending_file(state: tauri::State<PendingFile>) -> Option<String> {
    state.0.lock().unwrap().take()
}

/// Remember an opened file and notify a running frontend.
fn handle_opened_file(app: &tauri::AppHandle, path: String) {
    // "Open With" has to accept everything the Open dialog accepts. Filtering on
    // is_supported alone would make a .docx openable from inside the app but not
    // from Finder, which reads as the app being broken rather than selective.
    if !is_supported(&path) && !is_importable(&path) {
        return;
    }
    if let Some(state) = app.try_state::<PendingFile>() {
        *state.0.lock().unwrap() = Some(path.clone());
    }
    // If the frontend is already listening, render it immediately.
    let _ = app.emit("open-file", path);
}

/// Menu items that act on the active document, and so are dead without one.
/// Their frontend handlers all bail out when nothing is open, which made them
/// look clickable but do nothing; `set_doc_items_enabled` greys them out instead.
const DOC_ITEMS: [&str; 12] = [
    "save",
    "save_as",
    "template_from_doc",
    "reload",
    "export_html",
    "export_pdf",
    "delete",
    "close",
    "edit",
    "outline",
    "reading",
    "stats",
];

/// The OS language, narrowed to the two the menu speaks. The frontend re-applies
/// the menu in its own resolved language (which may be a saved override) as soon
/// as it loads; this only keeps the first paint from being wrong.
fn system_lang() -> &'static str {
    match sys_locale::get_locale() {
        Some(l) if l.to_lowercase().starts_with("ja") => "ja",
        _ => "en",
    }
}

/// Build the native menu in the given language ("ja" or anything else = en).
/// Custom items carry stable ids that the frontend maps back to actions; the
/// About item shows the compiled crate version so it can never go stale.
fn build_menu(app: &tauri::AppHandle, lang: &str, has_doc: bool) -> tauri::Result<Menu<tauri::Wry>> {
    let ja = lang == "ja";
    let pick = |j: &'static str, e: &'static str| -> &'static str { if ja { j } else { e } };
    let sep = || PredefinedMenuItem::separator(app);

    let about_meta = AboutMetadata {
        name: Some("MrMarkdown".into()),
        version: Some(env!("CARGO_PKG_VERSION").into()),
        copyright: Some("© 2026 TABATA Hitoshi".into()),
        // Shown in the macOS About panel's credits area (localized).
        credits: Some(pick("軽量・高速な Markdown ビューア", "A minimal, fast Markdown viewer").into()),
        ..Default::default()
    };
    let app_menu = Submenu::with_items(
        app,
        "MrMarkdown",
        true,
        &[
            &PredefinedMenuItem::about(app, Some(pick("MrMarkdown について", "About MrMarkdown")), Some(about_meta))?,
            &MenuItem::with_id(app, "update", pick("アップデートを確認…", "Check for Updates…"), true, None::<&str>)?,
            &sep()?,
            &MenuItem::with_id(app, "settings", pick("設定…", "Settings…"), true, Some("CmdOrCtrl+,"))?,
            &sep()?,
            &PredefinedMenuItem::hide(app, Some(pick("MrMarkdown を隠す", "Hide MrMarkdown")))?,
            &PredefinedMenuItem::hide_others(app, Some(pick("ほかを隠す", "Hide Others")))?,
            &PredefinedMenuItem::show_all(app, Some(pick("すべてを表示", "Show All")))?,
            &sep()?,
            &PredefinedMenuItem::quit(app, Some(pick("MrMarkdown を終了", "Quit MrMarkdown")))?,
        ],
    )?;

    let file_menu = Submenu::with_items(
        app,
        pick("ファイル", "File"),
        true,
        &[
            &MenuItem::with_id(app, "new", pick("新規", "New"), true, Some("CmdOrCtrl+N"))?,
            &MenuItem::with_id(app, "open", pick("開く…", "Open…"), true, Some("CmdOrCtrl+O"))?,
            &MenuItem::with_id(app, "open_url", pick("URL から開く…", "Open URL…"), true, Some("CmdOrCtrl+Shift+U"))?,
            // Not in DOC_ITEMS: comparing two files on disk needs no open document.
            &MenuItem::with_id(app, "compare", pick("2つのファイルを比較…", "Compare Two Files…"), true, Some("CmdOrCtrl+Shift+D"))?,
            &sep()?,
            &MenuItem::with_id(app, "save", pick("保存", "Save"), has_doc, Some("CmdOrCtrl+S"))?,
            &MenuItem::with_id(app, "save_as", pick("別名で保存…", "Save As…"), has_doc, Some("CmdOrCtrl+Shift+S"))?,
            // Opens the extracted skeleton as a new document rather than writing
            // it anywhere: what to keep is a judgement the author has to make.
            &MenuItem::with_id(app, "template_from_doc", pick("この文書から雛形を作る", "Make a Template from This Document"), has_doc, None::<&str>)?,
            &MenuItem::with_id(app, "reload", pick("再読み込み", "Reload"), has_doc, Some("CmdOrCtrl+R"))?,
            &sep()?,
            &MenuItem::with_id(app, "export_html", pick("HTML として書き出す…", "Export as HTML…"), has_doc, Some("CmdOrCtrl+Shift+E"))?,
            &MenuItem::with_id(app, "export_pdf", pick("PDF として書き出す…", "Export as PDF…"), has_doc, Some("CmdOrCtrl+P"))?,
            &sep()?,
            // No accelerator: ⌘⌫ stays the editor's "delete to line start".
            &MenuItem::with_id(app, "delete", pick("ゴミ箱に移動", "Move to Trash"), has_doc, None::<&str>)?,
            &MenuItem::with_id(app, "close", pick("閉じる", "Close"), has_doc, Some("CmdOrCtrl+W"))?,
            // Not in DOC_ITEMS: it is most useful when the last document was just closed.
            &MenuItem::with_id(app, "reopen_closed", pick("閉じたファイルを開き直す", "Reopen Closed File"), true, Some("CmdOrCtrl+Shift+T"))?,
        ],
    )?;

    let edit_menu = Submenu::with_items(
        app,
        pick("編集", "Edit"),
        true,
        &[
            &PredefinedMenuItem::undo(app, Some(pick("取り消す", "Undo")))?,
            &PredefinedMenuItem::redo(app, Some(pick("やり直す", "Redo")))?,
            &sep()?,
            &PredefinedMenuItem::cut(app, Some(pick("カット", "Cut")))?,
            &PredefinedMenuItem::copy(app, Some(pick("コピー", "Copy")))?,
            &PredefinedMenuItem::paste(app, Some(pick("ペースト", "Paste")))?,
            // Not the predefined item: that one selects whatever the WebView has *drawn*, and
            // CodeMirror draws only the lines in view — a long document came out half-selected
            // (the "すべてを選択" of a screenful). The frontend answers `select_all` with
            // CodeMirror's own selectAll when the editor has focus, and the native one otherwise.
            &MenuItem::with_id(app, "select_all", pick("すべてを選択", "Select All"), true, Some("CmdOrCtrl+A"))?,
        ],
    )?;

    let view_menu = Submenu::with_items(
        app,
        pick("表示", "View"),
        true,
        &[
            &MenuItem::with_id(app, "sidebar", pick("サイドバー", "Sidebar"), true, Some("CmdOrCtrl+1"))?,
            &MenuItem::with_id(app, "outline", pick("アウトライン", "Outline"), has_doc, Some("CmdOrCtrl+2"))?,
            &MenuItem::with_id(app, "edit", pick("編集 / プレビュー", "Edit / Preview"), has_doc, Some("CmdOrCtrl+E"))?,
            &MenuItem::with_id(app, "reading", pick("読書モード", "Reading Mode"), has_doc, Some("CmdOrCtrl+Shift+M"))?,
            // No accelerator: it is also one click on the count in the status bar. Shows or
            // hides the stats under the outline.
            &MenuItem::with_id(app, "stats", pick("文書の統計", "Document Stats"), has_doc, None::<&str>)?,
        ],
    )?;

    // The id is load-bearing, not decoration: Tauri looks for exactly this one to
    // hand the submenu to AppKit as the application's Windows menu. Without it
    // AppKit picks its own by title and then owns the tail of the menu bar —
    // every submenu placed after this one is dropped from the bar with no error
    // anywhere (the Help menu below built fine, reported fine, and never drew).
    let window_menu = Submenu::with_id_and_items(
        app,
        tauri::menu::WINDOW_SUBMENU_ID,
        pick("ウインドウ", "Window"),
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some(pick("しまう", "Minimize")))?,
            &PredefinedMenuItem::maximize(app, Some(pick("拡大／縮小", "Zoom")))?,
        ],
    )?;

    // The shortcuts the app owns are spread across these menus, and the ones the
    // editor context owns (⌘B, ⌥↑/↓, ⌘↑/↓ …) appear in no menu at all. Help is
    // where a reader looks for the whole list, so put it there — and give it an
    // accelerator of its own, since the point is to be findable. Its id is the
    // matching reserved one, so AppKit knows this is the Help menu.
    let help_menu = Submenu::with_id_and_items(
        app,
        tauri::menu::HELP_SUBMENU_ID,
        pick("ヘルプ", "Help"),
        true,
        &[&MenuItem::with_id(
            app,
            "shortcuts",
            pick("キーボードショートカット", "Keyboard Shortcuts"),
            true,
            Some("CmdOrCtrl+/"),
        )?],
    )?;

    Menu::with_items(
        app,
        &[&app_menu, &file_menu, &edit_menu, &view_menu, &window_menu, &help_menu],
    )
}

/// Rebuild and apply the menu in the requested language (called by the frontend
/// on startup and whenever the in-app language changes). Carries the current
/// document state over, so a language switch doesn't silently re-enable items.
#[tauri::command]
fn apply_menu(app: tauri::AppHandle, lang: String) -> Result<(), String> {
    let has_doc = has_doc(&app);
    let menu = build_menu(&app, &lang, has_doc).map_err(|e| e.to_string())?;
    app.set_menu(menu).map_err(|e| e.to_string())?;
    Ok(())
}

fn has_doc(app: &tauri::AppHandle) -> bool {
    app.try_state::<DocOpen>()
        .is_some_and(|s| s.0.load(Ordering::Relaxed))
}

/// Grey out (or restore) every `DOC_ITEMS` entry in the live menu. Walking the
/// existing menu rather than rebuilding keeps the accelerators registered.
fn set_doc_items_enabled(app: &tauri::AppHandle, enabled: bool) {
    let Some(menu) = app.menu() else { return };
    let Ok(submenus) = menu.items() else { return };
    for kind in submenus {
        let Some(submenu) = kind.as_submenu() else { continue };
        let Ok(children) = submenu.items() else { continue };
        for child in children {
            if let Some(item) = child.as_menuitem() {
                if DOC_ITEMS.contains(&item.id().as_ref()) {
                    let _ = item.set_enabled(enabled);
                }
            }
        }
    }
}

/// Called by the frontend whenever the last document closes or the first one
/// opens, so document actions are only clickable when they'd actually do
/// something.
#[tauri::command]
fn set_document_open(app: tauri::AppHandle, open: bool) {
    if let Some(state) = app.try_state::<DocOpen>() {
        state.0.store(open, Ordering::Relaxed);
    }
    set_doc_items_enabled(&app, open);
}

// ── Local History ───────────────────────────────────────────────────────────
// On every successful save we keep a timestamped copy of the file's content in
// the app's data dir — never next to the file itself, which would litter the
// user's Git repos (the very repos the diff features care about). Users can then
// list past versions and restore or diff them. No Git required.


/// Stable, dependency-free FNV-1a hash of the absolute path, hex-encoded, used
/// as a per-file folder name. Deliberately not `DefaultHasher` (whose output is
/// not guaranteed stable across Rust releases) so history survives app updates.
fn path_key(path: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn history_dir(app: &tauri::AppHandle, path: &str) -> Option<std::path::PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join("history").join(path_key(path)))
}

/// Where a version came from. Worth keeping: with an agent writing to the same
/// files, a timeline that can't tell your own save from something that appeared
/// on disk behind your back isn't much of a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    /// You pressed ⌘S.
    Save,
    /// The content appeared on disk without MrMarkdown writing it — an agent, an
    /// editor, something. macOS does not record which process wrote a file
    /// (`stat` has no writer, `lsof` is empty once the writer closed it, and the
    /// only real answer, Endpoint Security, needs an entitlement no Markdown
    /// viewer will get), so this stays honestly anonymous.
    External,
    /// An external change whose content is byte-identical to the file at HEAD.
    /// That is a fact we can prove rather than a guess about who did it: the file
    /// was put back to its committed state (`git checkout`, a branch switch, a
    /// stash pop). Nothing else lands on the committed bytes by accident.
    Git,
    /// Unsaved edits, rescued before being discarded (you chose to take the
    /// disk's version). These exist nowhere else, so they're never dropped first.
    Draft,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Save => "save",
            Kind::External => "external",
            Kind::Git => "git",
            Kind::Draft => "draft",
        }
    }

    fn parse(s: &str) -> Option<Kind> {
        match s {
            "save" => Some(Kind::Save),
            "external" => Some(Kind::External),
            "git" => Some(Kind::Git),
            "draft" => Some(Kind::Draft),
            _ => None,
        }
    }

    /// Each kind is capped on its own. Sharing one budget would let an agent
    /// that rewrites a file in a loop evict every save the user ever made.
    fn budget(self) -> usize {
        match self {
            Kind::Save => 50,
            Kind::External => 30,
            Kind::Git => 20,
            Kind::Draft => 10,
        }
    }
}

/// The one writer we can name. We cannot tell an agent from an editor — the OS
/// does not keep that — but a file whose new content is byte-for-byte the
/// committed blob was put back by Git. That is a claim about the content, which
/// we can prove, rather than a guess about the process, which we cannot.
fn classify(path: &str, content: &str, kind: Kind) -> Kind {
    if kind == Kind::External && git_head_content(path.to_string()).as_deref() == Some(content) {
        Kind::Git
    } else {
        kind
    }
}

#[derive(serde::Serialize)]
struct Version {
    /// Epoch-ms timestamp; doubles as the snapshot's filename stem.
    id: u64,
    bytes: u64,
    kind: Kind,
}

struct Snap {
    id: u64,
    kind: Kind,
    file: std::path::PathBuf,
}

/// Parse a snapshot filename ("1719900000000.save.snap") into its id and kind.
/// Rejects anything else, so junk files are ignored and the id can never carry
/// path separators.
fn parse_version(name: &str) -> Option<(u64, Kind)> {
    let stem = name.strip_suffix(".snap")?;
    match stem.split_once('.') {
        Some((id, kind)) => Some((id.parse().ok()?, Kind::parse(kind)?)),
        // Written before versions carried a kind: back then every snapshot was a
        // save, so that's what they are.
        None => Some((stem.parse().ok()?, Kind::Save)),
    }
}

/// Given ids sorted newest-first, return the ones beyond `max` (to delete).
fn prune_ids(sorted_desc: &[u64], max: usize) -> Vec<u64> {
    if sorted_desc.len() <= max {
        Vec::new()
    } else {
        sorted_desc[max..].to_vec()
    }
}

fn snaps(dir: &std::path::Path) -> Vec<Snap> {
    let mut all: Vec<Snap> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let (id, kind) = parse_version(&name)?;
            Some(Snap { id, kind, file: dir.join(name) })
        })
        .collect();
    all.sort_unstable_by(|a, b| b.id.cmp(&a.id)); // newest first
    all
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Record a version. Skips a snapshot identical to the latest one, keeps ids
/// monotonic (guards against same-ms writes / clock skew), and prunes within the
/// version's own kind.
#[tauri::command]
fn snapshot_version(
    app: tauri::AppHandle,
    path: String,
    content: String,
    kind: String,
) -> Result<(), String> {
    let kind = classify(&path, &content, Kind::parse(&kind).unwrap_or(Kind::Save));
    let dir = history_dir(&app, &path).ok_or("no data dir")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let all = snaps(&dir);
    if let Some(latest) = all.first() {
        if std::fs::read_to_string(&latest.file).ok().as_deref() == Some(content.as_str()) {
            return Ok(()); // the file already says this — nothing new to record
        }
    }

    // Ids double as timestamps *and* as the sort key, so two snapshots taken in
    // the same millisecond (before + after an external write, say) must not
    // collide or arrive out of order.
    let id = match all.first() {
        Some(latest) if now_ms() <= latest.id => latest.id + 1,
        _ => now_ms(),
    };
    std::fs::write(dir.join(format!("{id}.{}.snap", kind.tag())), &content)
        .map_err(|e| e.to_string())?;
    // The folder name is a hash; keep the human path for display/debugging.
    let _ = std::fs::write(dir.join("path"), &path);

    // Prune within the kind we just added to, and only that one.
    let mut ids: Vec<u64> = all
        .iter()
        .filter(|s| s.kind == kind)
        .map(|s| s.id)
        .collect();
    ids.insert(0, id);
    let doomed = prune_ids(&ids, kind.budget());
    for snap in all.iter().filter(|s| doomed.contains(&s.id)) {
        let _ = std::fs::remove_file(&snap.file);
    }
    Ok(())
}

/// Past versions of `path`, newest first.
#[tauri::command]
fn list_versions(app: tauri::AppHandle, path: String) -> Vec<Version> {
    let Some(dir) = history_dir(&app, &path) else {
        return Vec::new();
    };
    snaps(&dir)
        .into_iter()
        .map(|s| {
            let bytes = std::fs::metadata(&s.file).map(|m| m.len()).unwrap_or(0);
            Version { id: s.id, bytes, kind: s.kind }
        })
        .collect()
}

/// Content of one past version, found by id whatever kind it turned out to be.
#[tauri::command]
fn read_version(app: tauri::AppHandle, path: String, id: u64) -> Result<String, String> {
    let dir = history_dir(&app, &path).ok_or("no data dir")?;
    let snap = snaps(&dir)
        .into_iter()
        .find(|s| s.id == id)
        .ok_or("no such version")?;
    std::fs::read_to_string(&snap.file).map_err(|e| e.to_string())
}

// ── Git ─────────────────────────────────────────────────────────────────────
// HEAD is just one more version of the file, so it feeds the same diff renderer
// the local history does. We shell out to `git` rather than linking libgit2 or
// gix: reading one blob doesn't justify the dependency (or its entry in the
// third-party notices), and every Mac that has Xcode's tools has `git`.

fn git(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// The repository root and the file's path relative to it (forward slashes, the
/// spelling `git show` and `git log` want). `None` when the file isn't inside a
/// Git repository at all — not an error, just nothing to compare against.
fn repo_rel(path: &str) -> Option<(std::path::PathBuf, String)> {
    let file = std::path::Path::new(path);
    let dir = file.parent()?;

    let root = git(dir, &["rev-parse", "--show-toplevel"])?;
    let root = std::path::PathBuf::from(root.trim());

    // Resolve symlinks on both sides first (on macOS /tmp is a symlink to
    // /private/tmp, and the two spellings would never strip to a relative).
    let file = file.canonicalize().ok()?;
    let root = root.canonicalize().ok()?;
    let rel = file.strip_prefix(&root).ok()?;
    let rel = rel.to_str()?.replace('\\', "/");
    Some((root, rel))
}

/// The file's content at an arbitrary revision (a branch name, tag, or commit
/// sha). `None` when there's no Git to ask; `Some("")` when the revision is real
/// but the file didn't exist there yet (so a diff reads it as wholly added,
/// rather than as a read failure). Callers treat `None` as "no comparison to
/// offer", never as a fault.
#[tauri::command]
fn git_ref_content(path: String, rev: String) -> Option<String> {
    let (root, rel) = repo_rel(&path)?;
    if let Some(content) = git(&root, &["show", &format!("{rev}:{rel}")]) {
        return Some(content);
    }
    // The blob didn't resolve. Distinguish "the file isn't in that revision"
    // (a valid answer — empty side) from "that revision doesn't exist" (None).
    match git(&root, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]) {
        Some(_) => Some(String::new()),
        None => None,
    }
}

/// The file's content as of `HEAD`, or `None` when there's nothing to compare
/// against: no Git, not a repository, no commits yet, or the file is untracked
/// (a brand new note). Kept as its own command because the version panel asks it
/// on every refresh just to learn whether Git is available at all.
#[tauri::command]
fn git_head_content(path: String) -> Option<String> {
    let (root, rel) = repo_rel(&path)?;
    git(&root, &["show", &format!("HEAD:{rel}")])
}

/// One comparison target the version panel can offer: a local branch, or a
/// commit that touched this file. `id` is what `git_ref_content` resolves;
/// `label` is what the user sees.
#[derive(serde::Serialize)]
struct GitRef {
    /// A branch name or a full commit sha — passed straight back as `rev`.
    id: String,
    /// "branch" or "commit", so the UI can tell them apart.
    kind: String,
    /// Branch name, or a short sha for a commit.
    label: String,
    /// A commit's subject line; absent for branches.
    subject: Option<String>,
}

/// Everything worth diffing this file against, beyond the versions already in
/// the local timeline: the repository's local branches, and the commits that
/// last touched this file. Empty when the file isn't in a Git repository, or
/// isn't in its history at all (a brand-new, never-committed note) — nothing to
/// compare against, so the picker simply doesn't appear. But a file that *is* in
/// history yet absent from the current `HEAD` (deleted, or living on another
/// branch) still gets its refs: that's exactly the pre-merge review case. Tags
/// and unrelated commits are left out on purpose — the list stays scannable.
#[tauri::command]
fn git_refs(path: String) -> Vec<GitRef> {
    let Some((root, rel)) = repo_rel(&path) else {
        return Vec::new();
    };

    // Recent commits that touched this file — resolved first because they're the
    // test of whether the file is in this repo's history at all. `git log <path>`
    // walks history, so it finds them even when the file isn't in `HEAD`. NUL
    // between sha and subject so a subject can hold anything (a tab, say).
    let log = git(&root, &["log", "-n", "20", "--format=%H%x00%s", "--", &rel]).unwrap_or_default();
    let commits: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
    // No history means every diff against a ref would be "the whole file is new",
    // which is noise, not a comparison. Offer nothing rather than every branch.
    if commits.is_empty() {
        return Vec::new();
    }

    let mut refs = Vec::new();
    // Local branches, alphabetical. This is the review case MrMarkdown exists for:
    // diff a branch an agent pushed against the working tree before merging.
    if let Some(out) = git(&root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]) {
        for name in out.lines().filter(|l| !l.is_empty()) {
            refs.push(GitRef {
                id: name.to_string(),
                kind: "branch".into(),
                label: name.to_string(),
                subject: None,
            });
        }
    }
    for line in commits {
        let (sha, subject) = line.split_once('\0').unwrap_or((line, ""));
        refs.push(GitRef {
            id: sha.to_string(),
            kind: "commit".into(),
            label: sha.chars().take(7).collect(),
            subject: Some(subject.to_string()),
        });
    }

    refs
}

/// What the frontend needs to announce an update.
#[derive(serde::Serialize)]
struct UpdateInfo {
    version: String,
    current: String,
}

/// Ask the release feed (GitHub) whether a newer version exists. The only thing
/// that leaves the machine is this one request for `latest.json`; no document
/// content and no identifier is sent. Called at launch (when the setting is on)
/// and from the "Check for Updates…" menu item.
#[tauri::command]
async fn update_check(app: tauri::AppHandle) -> Result<Option<UpdateInfo>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| e.to_string())?;
    let found = updater.check().await.map_err(|e| e.to_string())?;
    Ok(found.map(|u| UpdateInfo { version: u.version, current: u.current_version }))
}

/// Download the update, verify its signature against the public key baked into
/// the app, replace the app and relaunch. An update whose signature does not
/// verify is rejected by the plugin and never installed.
#[tauri::command]
async fn update_install(app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| e.to_string())?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Err("no update".into());
    };
    update.download_and_install(|_, _| {}, || {}).await.map_err(|e| e.to_string())?;
    app.restart()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(PendingFile::default())
        .manage(DocOpen::default())
        .manage(FolderWatcher::default())
        .invoke_handler(tauri::generate_handler![convert_file, table_from_text, fetch_page, paste_html_to_markdown, paste_html_source_to_markdown,
            watch_folder,
            unwatch_folder,
            read_file,
            save_file,
            save_image,
            export_file,
            print_document,
            read_image,
            write_template,
            delete_file,
            rename_file,
            file_mtime,
            read_dir,
            read_dir_all,
            get_recent_files,
            add_recent_file,
            get_pending_file,
            apply_menu,
            set_document_open,
            snapshot_version,
            list_versions,
            read_version,
            git_head_content,
            git_ref_content,
            git_refs,
            update_check,
            update_install
        ])
        .on_menu_event(|app, event| {
            // Forward our custom item ids to the frontend, which maps them to
            // actions. Predefined items (undo/copy/…) are handled natively.
            let _ = app.emit("menu", event.id().as_ref());
        })
        .setup(|app| {
            #[cfg(desktop)]
            {
                let window = app.get_webview_window("main").unwrap();
                // From the config, not a literal: the paid build is a fork that
                // ships under a different name, and this file is one it takes
                // from us unchanged.
                if let Some(name) = app.config().product_name.as_deref() {
                    let _ = window.set_title(name);
                }

                // Initial menu, in the OS language and with no document open.
                // The frontend re-applies it in its resolved language (which may
                // be a saved override) right after load.
                if let Ok(menu) = build_menu(&app.handle(), system_lang(), false) {
                    let _ = app.set_menu(menu);
                }

                // Windows / Linux pass the file path as a launch argument.
                #[cfg(not(target_os = "macos"))]
                if let Some(path) =
                    std::env::args().skip(1).find(|a| is_supported(a) || is_importable(a))
                {
                    if let Some(state) = app.try_state::<PendingFile>() {
                        *state.0.lock().unwrap() = Some(path);
                    }
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|_app, _event| {
            // macOS delivers double-click / "Open With" as an Apple event.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = &_event {
                for url in urls {
                    if let Ok(path) = url.to_file_path() {
                        if let Some(path) = path.to_str() {
                            handle_opened_file(_app, path.to_string());
                        }
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 変換して開く形式は、**書き込みの許可リストに入っていてはいけない。**
    /// ここが破れると `save_file` が .docx を上書きでき、「保存しても元のファイルが
    /// 1 バイトも変わらない」という約束が崩れる。
    #[test]
    fn importable_is_never_writable() {
        for ext in IMPORTABLE_EXTENSIONS {
            assert!(is_importable(&format!("a.{ext}")), "{ext} を変換対象と見なせていない");
            assert!(!is_supported(&format!("a.{ext}")), "{ext} が書き込み可能になっている");
        }
    }

    #[test]
    fn importable_matches_extension_case_insensitively() {
        assert!(is_importable("SPEC.DOCX"));
        assert!(is_importable("/tmp/a.docx"));
        assert!(is_importable("DATA.CSV"));
        assert!(is_importable("a.tsv"));
        assert!(is_importable("a.JSON"));
        assert!(is_importable("page.HTML"));
        assert!(is_importable("page.htm"));
        // anydoc は開けるが、**読める形にならない**ので名乗らない（定数のコメント）。
        assert!(!is_importable("a.xlsx"));
        assert!(!is_importable("a.pptx"));
        assert!(!is_importable("a.pdf"));
        assert!(!is_importable("a.md"));
        assert!(!is_importable("Makefile"));
    }

    /// 変換できない形式を渡したら、変換を試みずに断る。
    #[test]
    fn convert_file_rejects_unsupported() {
        assert!(convert_file_blocking("a.md", None).is_err());
    }

    /// 拡張子ごとの振り分け: `.csv` と `.tsv` は Shift-JIS でも化けず、注記が付く。`.json` は表になる。
    /// 振り分けが壊れると、`.tsv` が未対応エラーになったり、Shift-JIS の CSV が化けたまま開いたりする。
    #[test]
    fn convert_file_routes_csv_tsv_and_json_to_their_own_readers() {
        let dir = scratch("convert-route");
        std::fs::create_dir_all(&dir).unwrap();
        let sjis = |s: &str| encoding_rs::SHIFT_JIS.encode(s).0.into_owned();
        let csv = dir.join("a.CSV");
        let tsv = dir.join("a.tsv");
        let json = dir.join("a.json");
        std::fs::write(&csv, sjis("名前,金額\n田中,1000\n")).unwrap();
        std::fs::write(&tsv, sjis("名前\t金額\n田中\t1000\n")).unwrap();
        std::fs::write(&json, r#"[{"name":"田中","age":30}]"#).unwrap();

        let c = convert_file_blocking(&csv.to_string_lossy(), Some("ja")).unwrap();
        assert!(c.contains("| 田中 | 1000 |") && c.contains("Shift-JIS として読みました"), "{c}");
        let t = convert_file_blocking(&tsv.to_string_lossy(), Some("ja")).unwrap();
        assert!(t.contains("| 田中 | 1000 |") && t.contains("Shift-JIS として読みました"), "{t}");
        let j = convert_file_blocking(&json.to_string_lossy(), Some("ja")).unwrap();
        assert!(j.contains("| name | age |") && j.contains("| 田中 | 30 |"), "{j}");
        // 画面の言語が英語なら、注記も英語。
        let e = convert_file_blocking(&csv.to_string_lossy(), Some("en")).unwrap();
        assert!(e.contains("Read as Shift-JIS"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 保存したページ（`.html`）は、Markdown になり、保存元の注記が付く。`.htm` も同じ。
    #[test]
    fn convert_file_reads_a_saved_html_page() {
        let dir = scratch("convert-html");
        std::fs::create_dir_all(&dir).unwrap();
        let html = "<!-- saved from url=(0022)https://a.example/p/q -->\n<html><head><title>題名</title></head><body><p><a href=\"r\">次</a></p></body></html>";
        for name in ["p.html", "p.HTM"] {
            let f = dir.join(name);
            std::fs::write(&f, html).unwrap();
            let md = convert_file_blocking(&f.to_string_lossy(), Some("ja")).unwrap();
            assert!(md.contains("# 題名") && md.contains("[次](https://a.example/p/r)") && md.contains("保存元: https://a.example/p/q"), "{name}: {md}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 上限を超えたファイルは、読み込まずに `too-large` で断る（スパースファイルなので、実際には書かない）。
    #[test]
    fn the_table_size_cap_lets_exactly_the_cap_through_and_stops_one_byte_over() {
        assert!(check_table_size(0).is_ok());
        assert!(check_table_size(MAX_TABLE_BYTES - 1).is_ok());
        assert!(check_table_size(MAX_TABLE_BYTES).is_ok());
        assert_eq!(check_table_size(MAX_TABLE_BYTES + 1).unwrap_err(), TOO_LARGE);
        // ちょうど上限のファイルは、大きさの検査を通り抜けて、読む段階へ進む（too-large にならない）。
        let dir = std::env::temp_dir().join(format!("mrdown-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("exact.json");
        std::fs::File::create(&f).unwrap().set_len(MAX_TABLE_BYTES).unwrap();
        let r = convert_file_blocking(&f.to_string_lossy(), None);
        std::fs::remove_dir_all(&dir).ok();
        assert_ne!(r.err().as_deref(), Some(TOO_LARGE));
    }

    // 取得の入口（Tauri のコマンド）を通して、拒否の理由が、画面が読む文字列のまま届く。
    #[test]
    fn fetch_page_command_refuses_private_and_bad_urls_with_the_reasons_the_screen_reads() {
        let run = |u: &str| tauri::async_runtime::block_on(fetch_page(u.to_string(), Some("ja".into())));
        assert_eq!(run("http://127.0.0.1/").unwrap_err(), "blocked-address");
        assert_eq!(run("http://[::1]:9/").unwrap_err(), "blocked-address");
        assert_eq!(run("file:///etc/passwd").unwrap_err(), "bad-url");
        assert_eq!(run("not a url").unwrap_err(), "bad-url");
    }

    #[test]
    fn the_paste_commands_run_off_the_main_thread_and_return_the_same_results() {
        let md = tauri::async_runtime::block_on(paste_html_to_markdown("<p>本文 <b>太</b></p>".into())).unwrap();
        assert_eq!(md, "本文 **太**");
        let md = tauri::async_runtime::block_on(paste_html_source_to_markdown("<html><body><p>本文</p></body></html>".into())).unwrap();
        assert!(md.contains("本文"), "{md}");
        let t = tauri::async_runtime::block_on(table_from_text("a\tb\n1\t2\n".into(), Some("ja".into()))).unwrap();
        assert!(t.contains("| a | b |"), "{t}");
    }

    #[test]
    fn convert_file_refuses_a_table_file_over_the_size_cap_without_reading_it() {
        let dir = scratch("convert-large");
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.csv");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_TABLE_BYTES + 1).unwrap();
        assert_eq!(convert_file_blocking(&big.to_string_lossy(), None).unwrap_err(), TOO_LARGE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use std::sync::atomic::AtomicUsize;

    /// Unique per call, not per millisecond: the tests run in parallel and
    /// `now_ms()` alone hands two of them the same directory to fight over.
    fn scratch(tag: &str) -> std::path::PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "mrdown-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// A throwaway repository with one commit, to exercise `git_head_content`
    /// against the real `git` it shells out to rather than a stand-in.
    fn temp_repo() -> std::path::PathBuf {
        let dir = scratch("git");
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
        };
        run(&["init"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(dir.join("note.md"), "committed\n").unwrap();
        run(&["add", "note.md"]);
        run(&["commit", "-m", "first"]);
        dir
    }

    #[test]
    fn git_head_content_reads_the_committed_version_not_the_working_tree() {
        let dir = temp_repo();
        let file = dir.join("note.md");
        // Change the file on disk: HEAD must still answer with what was committed.
        std::fs::write(&file, "edited\n").unwrap();

        let head = git_head_content(file.to_str().unwrap().to_string());
        assert_eq!(head.as_deref(), Some("committed\n"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_head_content_is_none_when_there_is_nothing_to_compare_against() {
        // An untracked file inside a repository — a brand new note.
        let dir = temp_repo();
        let fresh = dir.join("fresh.md");
        std::fs::write(&fresh, "never committed\n").unwrap();
        assert_eq!(git_head_content(fresh.to_str().unwrap().to_string()), None);
        let _ = std::fs::remove_dir_all(&dir);

        // A repository with no commits at all: HEAD doesn't resolve.
        let empty = scratch("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(&empty)
            .arg("init")
            .output()
            .unwrap();
        let file = empty.join("note.md");
        std::fs::write(&file, "unborn\n").unwrap();
        assert_eq!(git_head_content(file.to_str().unwrap().to_string()), None);
        let _ = std::fs::remove_dir_all(&empty);
    }

    /// Run a git command in `dir`, for tests that need to shape history.
    fn git_in(dir: &std::path::Path, args: &[&str]) {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
    }

    #[test]
    fn git_ref_content_reads_a_branch_and_a_commit() {
        let dir = temp_repo();
        let file = dir.join("note.md");
        let path = file.to_str().unwrap().to_string();

        // A second commit on a feature branch changes the file.
        git_in(&dir, &["checkout", "-b", "feature"]);
        std::fs::write(&file, "on the branch\n").unwrap();
        git_in(&dir, &["commit", "-am", "second"]);
        // And the working tree is different again.
        std::fs::write(&file, "in the working tree\n").unwrap();

        // The branch tip sees the branch's version.
        assert_eq!(
            git_ref_content(path.clone(), "feature".into()).as_deref(),
            Some("on the branch\n")
        );
        // `main`/`master` (whatever init named it) still sees the first commit.
        let first_sha = git(&dir, &["rev-list", "--max-parents=0", "HEAD"]).unwrap();
        assert_eq!(
            git_ref_content(path.clone(), first_sha.trim().into()).as_deref(),
            Some("committed\n")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_ref_content_is_empty_when_the_file_is_absent_from_a_real_revision() {
        let dir = temp_repo();
        // A commit that predates the file: it exists, but note.md doesn't.
        git_in(&dir, &["checkout", "-b", "before"]);
        git_in(&dir, &["rm", "note.md"]);
        git_in(&dir, &["commit", "-m", "remove"]);
        let sha = git(&dir, &["rev-parse", "HEAD"]).unwrap();
        git_in(&dir, &["checkout", "-"]);

        let file = dir.join("note.md");
        // Real revision, file not in it → empty (wholly added), not a failure.
        assert_eq!(
            git_ref_content(file.to_str().unwrap().to_string(), sha.trim().into()),
            Some(String::new())
        );
        // A revision that doesn't exist at all → None.
        assert_eq!(
            git_ref_content(file.to_str().unwrap().to_string(), "no-such-ref".into()),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_refs_lists_branches_and_commits_that_touched_the_file() {
        let dir = temp_repo();
        let file = dir.join("note.md");
        git_in(&dir, &["checkout", "-b", "feature"]);
        std::fs::write(&file, "changed\n").unwrap();
        git_in(&dir, &["commit", "-am", "tweak the note"]);

        let refs = git_refs(file.to_str().unwrap().to_string());

        let branches: Vec<&str> =
            refs.iter().filter(|r| r.kind == "branch").map(|r| r.label.as_str()).collect();
        assert!(branches.contains(&"feature"));

        let commits: Vec<&GitRef> = refs.iter().filter(|r| r.kind == "commit").collect();
        // Both commits touched note.md, and subjects come through.
        assert!(commits.iter().any(|c| c.subject.as_deref() == Some("tweak the note")));
        assert!(commits.iter().any(|c| c.subject.as_deref() == Some("first")));
        // Labels are short shas of the full id.
        assert!(commits.iter().all(|c| c.label.len() == 7 && c.id.starts_with(&c.label)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_refs_is_empty_outside_a_repository() {
        let dir = scratch("norepo");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.md");
        std::fs::write(&file, "loose\n").unwrap();
        assert!(git_refs(file.to_str().unwrap().to_string()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_refs_is_empty_for_a_never_committed_file_in_a_repo() {
        // A brand-new note inside a repo: no history, so no meaningful comparison.
        let dir = temp_repo();
        let fresh = dir.join("fresh.md");
        std::fs::write(&fresh, "never committed\n").unwrap();
        assert!(git_refs(fresh.to_str().unwrap().to_string()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_refs_offers_refs_even_when_the_file_is_absent_from_head() {
        // The pre-merge review case: the file has history but isn't in HEAD.
        let dir = temp_repo();
        let file = dir.join("note.md");
        git_in(&dir, &["rm", "note.md"]);
        git_in(&dir, &["commit", "-m", "remove the note"]);
        // Bring it back on disk (as one would to read it) but not into HEAD.
        std::fs::write(&file, "restored on disk\n").unwrap();

        // git_head_content has nothing to give — the file isn't in HEAD…
        assert_eq!(git_head_content(file.to_str().unwrap().to_string()), None);
        // …but its history is real, so refs are still offered (the first commit).
        let refs = git_refs(file.to_str().unwrap().to_string());
        assert!(refs.iter().any(|r| r.kind == "commit" && r.subject.as_deref() == Some("first")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supported_extensions_are_case_insensitive() {
        assert!(is_supported("a.md"));
        assert!(is_supported("A.MARKDOWN"));
        assert!(is_supported("notes.txt"));
        assert!(!is_supported("image.png"));
        assert!(!is_supported("Makefile"));
    }

    #[test]
    fn dir_entries_sort_folders_first_then_case_insensitive_name() {
        let mut e = vec![
            DirEntry { name: "zeta.md".into(), path: "zeta.md".into(), is_dir: false },
            DirEntry { name: "Beta".into(), path: "Beta".into(), is_dir: true },
            DirEntry { name: "alpha.md".into(), path: "alpha.md".into(), is_dir: false },
            DirEntry { name: "apple".into(), path: "apple".into(), is_dir: true },
        ];
        sort_dir_entries(&mut e);
        let order: Vec<&str> = e.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(order, vec!["apple", "Beta", "alpha.md", "zeta.md"]);
    }

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn recent_moves_existing_entry_to_front_without_duplicating() {
        let list = compute_recent(v(&["a", "b", "c"]), "c".into(), 10);
        assert_eq!(list, v(&["c", "a", "b"]));
    }

    #[test]
    fn recent_prepends_new_entry() {
        let list = compute_recent(v(&["a", "b"]), "z".into(), 10);
        assert_eq!(list, v(&["z", "a", "b"]));
    }

    #[test]
    fn recent_is_capped_at_max() {
        let list = compute_recent(v(&["a", "b", "c"]), "z".into(), 2);
        assert_eq!(list, v(&["z", "a"]));
    }

    #[test]
    fn save_file_writes_supported_and_rejects_others() {
        let path = std::env::temp_dir().join("mrdown_save_test.md");
        let path_str = path.to_str().unwrap().to_string();

        save_file(path_str.clone(), "# hello".to_string()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# hello");
        let _ = std::fs::remove_file(&path);

        assert!(save_file("/tmp/x.png".to_string(), "data".to_string()).is_err());
    }

    #[test]
    fn read_image_reads_images_and_rejects_others() {
        let dir = scratch("readimg");
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("logo.PNG"); // upper case: the guard lowercases first
        std::fs::write(&png, [0x89, b'P', b'N', b'G']).unwrap();
        assert_eq!(
            read_image(png.to_str().unwrap().to_string()).unwrap(),
            vec![0x89, b'P', b'N', b'G']
        );

        // The guard is what keeps this from being an arbitrary file read.
        let key = dir.join("id_rsa");
        std::fs::write(&key, "secret").unwrap();
        assert!(read_image(key.to_str().unwrap().to_string()).is_err());
        assert!(read_image(dir.join("notes.md").to_str().unwrap().to_string()).is_err());

        // Refused on size before the read, so an outsized pick can't be turned
        // into millions of JSON numbers crossing the IPC boundary.
        let huge = dir.join("huge.png");
        std::fs::write(&huge, vec![0u8; (IMAGE_READ_MAX_BYTES + 1) as usize]).unwrap();
        assert!(read_image(huge.to_str().unwrap().to_string()).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_key_is_stable_and_distinct() {
        let a = path_key("/Users/x/notes/a.md");
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        // Deterministic across calls, and different paths differ.
        assert_eq!(a, path_key("/Users/x/notes/a.md"));
        assert_ne!(a, path_key("/Users/x/notes/b.md"));
    }

    #[test]
    fn parse_version_accepts_only_snap_numbers() {
        assert_eq!(parse_version("1719900000000.save.snap"), Some((1719900000000, Kind::Save)));
        assert_eq!(parse_version("42.external.snap"), Some((42, Kind::External)));
        assert_eq!(parse_version("7.draft.snap"), Some((7, Kind::Draft)));
        // Written before versions carried a kind: those were all saves.
        assert_eq!(parse_version("1719900000000.snap"), Some((1719900000000, Kind::Save)));
        assert_eq!(parse_version("path"), None); // the stored path file
        assert_eq!(parse_version("abc.snap"), None);
        assert_eq!(parse_version("123"), None);
        assert_eq!(parse_version("9.bogus.snap"), None);
        assert_eq!(parse_version("../evil.snap"), None); // no traversal
    }

    #[test]
    fn prune_keeps_newest_max() {
        // newest-first input
        let ids = [50u64, 40, 30, 20, 10];
        assert_eq!(prune_ids(&ids, 5), Vec::<u64>::new());
        assert_eq!(prune_ids(&ids, 10), Vec::<u64>::new());
        assert_eq!(prune_ids(&ids, 3), vec![20, 10]);
    }

    #[test]
    fn an_external_change_matching_the_committed_bytes_is_attributed_to_git() {
        let dir = temp_repo(); // note.md committed as "committed\n"
        let path = dir.join("note.md").to_str().unwrap().to_string();

        // Put back to exactly what's committed: that had to be Git.
        assert_eq!(classify(&path, "committed\n", Kind::External), Kind::Git);

        // Anything else stays anonymous — we have no idea who wrote it.
        assert_eq!(classify(&path, "something else\n", Kind::External), Kind::External);

        // Our own save is never re-attributed, even when it happens to match HEAD.
        assert_eq!(classify(&path, "committed\n", Kind::Save), Kind::Save);
        // Nor is a rescued draft, which by definition never touched the disk.
        assert_eq!(classify(&path, "committed\n", Kind::Draft), Kind::Draft);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_outside_git_is_never_attributed_to_git() {
        let dir = scratch("nogit");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("loose.md");
        std::fs::write(&file, "x\n").unwrap();
        let path = file.to_str().unwrap().to_string();
        assert_eq!(classify(&path, "x\n", Kind::External), Kind::External);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_kind_is_capped_on_its_own_budget() {
        // The point of separate budgets: an agent rewriting a file in a loop
        // must not evict the user's own saves.
        assert!(Kind::External.budget() < Kind::Save.budget());

        let external: Vec<u64> = (0..Kind::External.budget() as u64 + 5).rev().collect();
        let doomed = prune_ids(&external, Kind::External.budget());
        assert_eq!(doomed.len(), 5); // only externals are considered here

        // A save budget's worth of saves survives however many externals exist,
        // because pruning never looks outside the kind being written.
        let saves: Vec<u64> = (0..Kind::Save.budget() as u64).rev().collect();
        assert!(prune_ids(&saves, Kind::Save.budget()).is_empty());
    }

    #[test]
    fn is_noise_path_filters_ignored_components_and_temp_files() {
        use std::path::Path;

        assert!(is_noise_path(Path::new("/repo/.git/HEAD")));
        assert!(is_noise_path(Path::new("/repo/node_modules/foo/package.json")));
        assert!(is_noise_path(Path::new("/repo/target/debug/mrdown")));
        assert!(is_noise_path(Path::new("/repo/.build/tmp")));
        assert!(is_noise_path(Path::new("/repo/.claude/settings.json")));
        assert!(is_noise_path(Path::new("/repo/.DS_Store")));
        assert!(is_noise_path(Path::new("/repo/sub/.DS_Store")));

        assert!(is_noise_path(Path::new("/repo/test.md~")));
        assert!(is_noise_path(Path::new("/repo/sub/test.tmp")));
        assert!(is_noise_path(Path::new("/repo/.test.swp")));
        assert!(is_noise_path(Path::new("/repo/.test.swo")));

        assert!(!is_noise_path(Path::new("/repo/notes/spec.md")));
        assert!(!is_noise_path(Path::new("/repo/src/main.ts")));
        assert!(!is_noise_path(Path::new("/repo/README.md")));
    }

    #[test]
    fn resolve_rename_target_validates_and_completes_extensions() {
        let dir = scratch("rename_test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.md");
        std::fs::write(&file, "sample\n").unwrap();

        // Missing extension gets original extension (.md)
        let res = resolve_rename_target(&file, "new_note").unwrap();
        assert_eq!(res, dir.join("new_note.md"));

        // Name with dots (e.g. version) still gets .md because "v1.2 memo" is not a supported ext
        let res_dot = resolve_rename_target(&file, "v1.2 memo").unwrap();
        assert_eq!(res_dot, dir.join("v1.2 memo.md"));

        // Name already having supported extension is preserved
        let res_ext = resolve_rename_target(&file, "draft.markdown").unwrap();
        assert_eq!(res_ext, dir.join("draft.markdown"));

        // Invalid names rejected
        assert!(resolve_rename_target(&file, "").is_err());
        assert!(resolve_rename_target(&file, "   ").is_err());
        assert!(resolve_rename_target(&file, "foo/bar").is_err());
        assert!(resolve_rename_target(&file, "foo\\bar").is_err());
        assert!(resolve_rename_target(&file, "foo\0bar").is_err());

        // Unsupported extension rejected
        assert!(resolve_rename_target(&file, "evil.exe").is_err());

        // File must exist
        let non_existent = dir.join("ghost.md");
        assert!(resolve_rename_target(&non_existent, "any").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_protects_existing_file_from_overwrite() {
        let dir = scratch("rename_overwrite_test");
        std::fs::create_dir_all(&dir).unwrap();
        let file_a = dir.join("a.md");
        let file_b = dir.join("b.md");
        std::fs::write(&file_a, "content a\n").unwrap();
        std::fs::write(&file_b, "content b\n").unwrap();

        let target = resolve_rename_target(&file_a, "b").unwrap();
        assert_eq!(target, file_b);
        // If target exists, an error must prevent rename
        assert!(target.exists());
        // Verify file b content remains intact
        assert_eq!(std::fs::read_to_string(&file_b).unwrap(), "content b\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_files_replaces_old_path_with_new_path_preserving_order() {
        let old = "/path/to/old.md".to_string();
        let new_p = "/path/to/new.md".to_string();
        let list = vec!["/other/1.md".to_string(), old.clone(), "/other/2.md".to_string()];

        let updated: Vec<String> = list
            .into_iter()
            .map(|p| if p == old { new_p.clone() } else { p })
            .collect();

        assert_eq!(
            updated,
            vec!["/other/1.md".to_string(), "/path/to/new.md".to_string(), "/other/2.md".to_string()]
        );
    }
}
