#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use chrono::Utc;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::Mutex,
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager, State,
};
use tauri_plugin_updater::UpdaterExt;
struct Store {
    db: Mutex<Connection>,
    active: Mutex<Option<String>>,
    notification: Mutex<Option<u32>>,
    search_session: Mutex<Option<(String, String)>>,
}
fn empty() -> Value {
    json!({"items":[],"outbox":[],"history":[],"cursor":0})
}
fn load(db: &Connection, account: &str) -> Result<Value, String> {
    let result = db.query_row("SELECT value FROM accounts WHERE id=?1", [account], |r| {
        r.get::<_, String>(0)
    });
    match result {
        Ok(v) => serde_json::from_str(&v).map_err(|e| e.to_string()),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(empty()),
        Err(e) => Err(e.to_string()),
    }
}
// Both callers hold the database lock and have loaded or checked this version.
fn save_loaded(db: &Connection, account: &str, state: &mut Value) -> Result<(), String> {
    state["_version"] = json!(state["_version"].as_u64().unwrap_or(0) + 1);
    db.execute(
        "INSERT INTO accounts(id,value) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET value=excluded.value",
        params![account, state.to_string()],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}
#[tauri::command]
fn get_state(account: String, store: State<Store>) -> Result<Value, String> {
    read_active(&store, &account)
}
fn read_active(store: &Store, account: &str) -> Result<Value, String> {
    let active = store.active.lock().map_err(|e| e.to_string())?;
    if active.as_deref() != Some(account) {
        return Err("Account changed. Reload the list.".into());
    }
    let db = store.db.lock().map_err(|e| e.to_string())?;
    load(&db, account)
}
#[tauri::command]
fn save_state(account: String, value: Value, store: State<Store>) -> Result<(), String> {
    if write_active(&store, &account, value)? {
        sidebar_changed();
    }
    Ok(())
}
fn write_active(store: &Store, account: &str, mut value: Value) -> Result<bool, String> {
    let active = store.active.lock().map_err(|e| e.to_string())?;
    if active.as_deref() != Some(account) {
        return Err("Account changed. Reload the list.".into());
    }
    if value.get("items").and_then(Value::as_array).is_none()
        || value.get("outbox").and_then(Value::as_array).is_none()
    {
        return Err("Invalid local state".into());
    }
    let db = store.db.lock().map_err(|e| e.to_string())?;
    let current = load(&db, &account)?;
    if current["_version"].as_u64().unwrap_or(0) != value["_version"].as_u64().unwrap_or(0) {
        return Err("Concurrent update; retry".into());
    }
    // A catch-up sync can return the exact state we already persisted. Keep
    // first saves and changes to outbox, cursor or history even if items match.
    if current["_version"].is_u64() && current == value {
        return Ok(false);
    }
    save_loaded(&db, account, &mut value)?;
    Ok(true)
}
trait Notifications {
    fn show(&self, previous: u32, title: &str) -> Result<u32, String>;
    fn close(&self, id: u32) -> Result<(), String>;
}
struct DbusNotifications;
impl Notifications for DbusNotifications {
    fn show(&self, previous: u32, title: &str) -> Result<u32, String> {
        let connection = dbus::blocking::Connection::new_session().map_err(|e| e.to_string())?;
        let proxy = connection.with_proxy(
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            std::time::Duration::from_secs(3),
        );
        let hints = std::collections::HashMap::<&str, dbus::arg::Variant<&str>>::new();
        let (id,): (u32,) = proxy
            .method_call(
                "org.freedesktop.Notifications",
                "Notify",
                (
                    "Task-tick",
                    previous,
                    "",
                    title,
                    "Open Task-tick to see your list.",
                    Vec::<&str>::new(),
                    hints,
                    -1i32,
                ),
            )
            .map_err(|e| e.to_string())?;
        Ok(id)
    }
    fn close(&self, id: u32) -> Result<(), String> {
        let connection = dbus::blocking::Connection::new_session().map_err(|e| e.to_string())?;
        let proxy = connection.with_proxy(
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            std::time::Duration::from_secs(3),
        );
        proxy
            .method_call("org.freedesktop.Notifications", "CloseNotification", (id,))
            .map_err(|e| e.to_string())
    }
}
fn change_account(
    store: &Store,
    account: Option<String>,
    notifications: &impl Notifications,
) -> Result<(), String> {
    let mut active = store.active.lock().map_err(|e| e.to_string())?;
    *active = None;
    *store.search_session.lock().map_err(|e| e.to_string())? = None;
    let mut current = store.notification.lock().map_err(|e| e.to_string())?;
    if let Some(id) = *current {
        notifications.close(id)?;
    }
    *current = None;
    *active = account;
    Ok(())
}
#[tauri::command]
fn activate_account(account: Option<String>, store: State<Store>) -> Result<(), String> {
    let result = change_account(&store, account, &DbusNotifications);
    // A failed transition may also have cleared the active account.
    sidebar_changed();
    result
}
#[tauri::command]
fn set_search_session(
    account: Option<String>,
    token: Option<String>,
    store: State<Store>,
) -> Result<(), String> {
    // In-memory only. Never return this token through the sidebar socket.
    let active = store.active.lock().map_err(|e| e.to_string())?;
    if account != *active {
        return Err("Account changed".into());
    }
    *store.search_session.lock().map_err(|e| e.to_string())? = account.zip(token);
    Ok(())
}
fn search_movies(store: &Store, request: &Value) -> Result<Value, String> {
    let account = store
        .active
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("Sign in first")?;
    if request["expectedAccount"].as_str() != Some(account.as_str()) {
        return Err("Account changed".into());
    }
    let (owner, token) = store
        .search_session
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("Open Task-tick to reconnect movie search")?;
    if owner != account {
        return Err("Account changed".into());
    }
    let query = request["query"].as_str().unwrap_or("").trim();
    if query.chars().count() < 2 || query.chars().count() > 200 {
        return Err("Enter a title between 2 and 200 characters".into());
    }
    let response = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .map_err(|_| "Movie search unavailable")?
        .get("https://task-tick-beige.vercel.app/api/movies")
        .query(&[("q", query)])
        .bearer_auth(token)
        .send()
        .map_err(|_| "Movie search needs a connection")?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            401 => "Your session is reconnecting. Try search again shortly.",
            429 => "Too many searches. Try again shortly.",
            _ => "Movie search unavailable. You can add the title manually.",
        }.into());
    }
    let result: Value = response
        .json()
        .map_err(|_| "Invalid movie search response")?;
    if store.active.lock().map_err(|e| e.to_string())?.as_deref() != Some(account.as_str()) {
        return Err("Account changed".into());
    }
    Ok(json!({"results":result["results"],"_account":account}))
}
#[tauri::command]
fn get_reminders(store: State<Store>) -> Result<bool, String> {
    let account = store
        .active
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("Sign in first")?;
    let db = store.db.lock().map_err(|e| e.to_string())?;
    Ok(db
        .query_row(
            "SELECT enabled FROM reminders WHERE account=?1",
            [account],
            |r| r.get(0),
        )
        .unwrap_or(false))
}
#[tauri::command]
fn set_reminders(enabled: bool, store: State<Store>) -> Result<(), String> {
    let account = store
        .active
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("Sign in first")?;
    let db = store.db.lock().map_err(|e| e.to_string())?;
    db.execute("INSERT INTO reminders(account,enabled) VALUES(?1,?2) ON CONFLICT(account) DO UPDATE SET enabled=excluded.enabled",params![account,enabled]).map_err(|e|e.to_string())?;
    Ok(())
}
fn notify_due(store: &Store) -> Result<(), String> {
    notify_due_with(store, &DbusNotifications)
}
fn notify_due_with(store: &Store, notifications: &impl Notifications) -> Result<(), String> {
    let active = store.active.lock().map_err(|e| e.to_string())?;
    let account = match active.clone() {
        Some(a) => a,
        None => return Ok(()),
    };
    let db = store.db.lock().map_err(|e| e.to_string())?;
    if !db
        .query_row(
            "SELECT enabled FROM reminders WHERE account=?1",
            [&account],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
    {
        return Ok(());
    }
    let state = load(&db, &account)?;
    let now = Utc::now();
    let mut due = Vec::new();
    if let Some(items) = state["items"].as_array() {
        for item in items {
            if item["done"] == true || !item["deletedAt"].is_null() {
                continue;
            }
            let Some(date) = item["dueAt"].as_str() else {
                continue;
            };
            let Ok(time) = chrono::DateTime::parse_from_rfc3339(date) else {
                continue;
            };
            if time > now {
                continue;
            }
            let id = item["id"].as_str().unwrap_or("");
            let notified = db
                .query_row(
                    "SELECT due_at FROM notified WHERE account=?1 AND id=?2",
                    params![account, id],
                    |r| r.get::<_, String>(0),
                )
                .unwrap_or_default();
            if notified != date {
                due.push((
                    id.to_string(),
                    date.to_string(),
                    item["title"]
                        .as_str()
                        .unwrap_or("A task is due")
                        .to_string(),
                ));
            }
        }
    }
    if due.is_empty() {
        return Ok(());
    }
    let title = if due.len() == 1 {
        due[0].2.clone()
    } else {
        format!("{} unfinished tasks are due", due.len())
    };
    let mut current = store.notification.lock().map_err(|e| e.to_string())?;
    let id = notifications.show(current.unwrap_or(0), &title)?;
    *current = Some(id);
    for (id, date, _) in due {
        db.execute("INSERT INTO notified(account,id,due_at) VALUES(?1,?2,?3) ON CONFLICT(account,id) DO UPDATE SET due_at=excluded.due_at",params![account,id,date]).map_err(|e|e.to_string())?;
    }
    Ok(())
}
#[tauri::command]
async fn check_update(app: tauri::AppHandle) -> Result<Option<String>, String> {
    if std::env::var_os("APPIMAGE").is_none() {
        return Ok(None);
    }
    Ok(app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?
        .map(|u| u.version))
}
#[tauri::command]
async fn install_update(app: tauri::AppHandle) -> Result<(), String> {
    if std::env::var_os("APPIMAGE").is_none() {
        return Err("Install the new package with your package manager.".into());
    }
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or("No update available")?;
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    app.restart();
}
fn socket_path() -> PathBuf {
    PathBuf::from(
        std::env::var("XDG_RUNTIME_DIR")
            .unwrap_or_else(|_| format!("/run/user/{}", std::env::var("UID").unwrap_or_default())),
    )
    .join("tick-and-done.sock")
}
fn ipc(store: &Store, request: Value) -> Result<Value, String> {
    // Keep the account boundary locked through this operation. A command from an
    // old sidebar view must never become an add/edit in a newly active account.
    if request["action"] == "search" {
        return search_movies(store, &request);
    }
    let active = store.active.lock().map_err(|e| e.to_string())?;
    let account = active.clone().ok_or("Open Task-tick and sign in first")?;
    let action = request["action"].as_str().unwrap_or("state");
    if action != "state" && request["expectedAccount"].as_str() != Some(account.as_str()) {
        return Err("Account changed. Refresh the sidebar and try again.".into());
    }
    let db = store.db.lock().map_err(|e| e.to_string())?;
    let mut state = load(&db, &account)?;
    if action == "state" {
        state["_account"] = json!(account);
        return Ok(state);
    }
    let kind = request["kind"]
        .as_str()
        .filter(|k| *k == "todo" || *k == "movie")
        .ok_or("Invalid list")?;
    let now = Utc::now().to_rfc3339();
    let id = request["id"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let patch;
    if action == "add" {
        let title = request["title"].as_str().unwrap_or("").trim();
        if title.is_empty() || title.chars().count() > 500 {
            return Err("Enter a title".into());
        }
        let mut value = json!({"title":title});
        if kind == "movie" && request["tmdbId"].as_u64().is_some() {
            let media = request["mediaType"]
                .as_str()
                .filter(|m| *m == "movie" || *m == "tv")
                .ok_or("Invalid media type")?;
            if let Some(existing) = state["items"].as_array().unwrap().iter().find(|i| {
                i["kind"] == "movie"
                    && i["deletedAt"].is_null()
                    && i["tmdbId"] == request["tmdbId"]
                    && i["mediaType"] == media
            }) {
                return Ok(json!({"existingId":existing["id"],"_account":account}));
            }
            value["tmdbId"] = request["tmdbId"].clone();
            value["mediaType"] = json!(media);
            if let Some(poster) = request["poster"]
                .as_str()
                .filter(|p| p.starts_with('/') && p.len() < 200)
            {
                value["poster"] = json!(poster);
            }
        }
        patch = value;
    } else if action == "toggle" {
        let item = state["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id && i["kind"] == kind && i["deletedAt"].is_null())
            .ok_or("Item not found")?;
        patch = json!({"done":!item["done"].as_bool().unwrap_or(false)});
    } else {
        return Err("Unsupported action".into());
    }
    let mutation = json!({"id":uuid::Uuid::new_v4().to_string(),"itemId":id,"kind":kind,"action":"patch","patch":patch});
    let items = state["items"].as_array_mut().ok_or("Invalid items")?;
    if let Some(item) = items.iter_mut().find(|i| i["id"] == id) {
        for (k, v) in patch.as_object().unwrap() {
            item[k] = v.clone()
        }
        item["updatedAt"] = json!(now);
    } else {
        let mut item = json!({"id":id,"kind":kind,"title":"","done":false,"notes":"","priority":0,"dueAt":null,"parentId":null,"position":Utc::now().timestamp_millis(),"rating":null,"mediaType":null,"tmdbId":null,"poster":null,"deletedAt":null,"updatedAt":now});
        for (k, v) in patch.as_object().unwrap() {
            item[k] = v.clone()
        }
        items.push(item);
    }
    let mut extra = vec![];
    if patch["done"] == true {
        for child in items
            .iter_mut()
            .filter(|i| i["parentId"] == id && i["done"] == false && i["deletedAt"].is_null())
        {
            child["done"] = json!(true);
            extra.push(json!({"id":uuid::Uuid::new_v4().to_string(),"itemId":child["id"],"kind":"todo","action":"patch","patch":{"done":true}}));
        }
    }
    state["outbox"]
        .as_array_mut()
        .ok_or("Invalid queue")?
        .push(mutation);
    state["outbox"].as_array_mut().unwrap().extend(extra);
    save_loaded(&db, &account, &mut state)?;
    state["_account"] = json!(account);
    Ok(state)
}
fn write_ipc_response(stream: &mut UnixStream, result: Result<Value, String>) {
    let response = result.unwrap_or_else(|error| json!({"error":error}));
    let _ = writeln!(stream, "{}", response);
}

// The sidebar reads authoritative state over the existing private socket.
// The marker contains no account ID, title or other user data.
fn sidebar_changed() {
    let path = socket_path().with_extension("changed");
    let _ = std::fs::write(path, b"changed");
}

// Keep one idle connection per visible sidebar. The kernel closes it even on
// abrupt exit. No heartbeat, polling thread or task data is needed.
fn watch_lifetime(watches: &mut Vec<UnixStream>, stream: UnixStream) {
    use std::io::{ErrorKind, Read};
    watches.retain_mut(|peer| {
        matches!(peer.read(&mut [0]), Err(e) if e.kind() == ErrorKind::WouldBlock)
    });
    if watches.len() < 8 && stream.set_nonblocking(true).is_ok() {
        watches.push(stream);
    }
}

fn serve_sidebar(listener: UnixListener, handle: tauri::AppHandle) {
    let mut watches = Vec::new();
    // A slow search must not stall the list, and the queue bounds concurrent lookups.
    let (search_tx, search_rx) = std::sync::mpsc::sync_channel::<(UnixStream, Value)>(1);
    let search_handle = handle.clone();
    std::thread::spawn(move || {
        for (mut stream, request) in search_rx {
            let result = ipc(&search_handle.state::<Store>(), request);
            write_ipc_response(&mut stream, result);
        }
    });
    for stream in listener.incoming().flatten() {
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        use std::io::Read;
        let request = reader.by_ref().take(65536).read_line(&mut line)
            .map_err(|_| "Invalid request".to_string())
            .and_then(|_| serde_json::from_str::<Value>(&line).map_err(|_| "Invalid request".to_string()));
        let mut stream = reader.into_inner();
        if request.as_ref().is_ok_and(|request| request["action"] == "watch") {
            watch_lifetime(&mut watches, stream);
            continue;
        }
        if request.as_ref().is_ok_and(|request| request["action"] == "search") {
            if let Err(std::sync::mpsc::TrySendError::Full((mut stream, _)) |
                std::sync::mpsc::TrySendError::Disconnected((mut stream, _))) =
                search_tx.try_send((stream, request.unwrap()))
            {
                write_ipc_response(&mut stream, Err("Movie search is busy. Try again shortly.".into()));
            }
            continue;
        }
        let changed = request.as_ref().is_ok_and(|request| matches!(request["action"].as_str(), Some("add" | "toggle")));
        let mut result = request.and_then(|request| ipc(&handle.state::<Store>(), request));
        // Sidebar mutations return the committed state directly. Only desktop
        // changes need to wake the sidebar via its file watcher.
        if let Ok(state) = &mut result {
            state["_liveness"] = json!(true);
            state["_watch"] = json!(socket_path().with_extension("changed").is_file());
        }
        if changed && result.is_ok() {
            if let Some(window) = handle.get_webview_window("main") {
                let _ = window.eval("window.dispatchEvent(new Event('tick-native-change'))");
            }
        }
        write_ipc_response(&mut stream, result);
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--ipc") {
        let raw = std::env::args()
            .nth(2)
            .unwrap_or_else(|| "{\"action\":\"state\"}".into());
        let search = serde_json::from_str::<Value>(&raw).is_ok_and(|value| value["action"] == "search");
        match UnixStream::connect(socket_path()) {
            Ok(mut stream) => {
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(if search { 26 } else { 3 })))
                    .ok();
                writeln!(stream, "{}", raw).ok();
                let mut output = String::new();
                match BufReader::new(stream).read_line(&mut output) {
                    Ok(n) if n > 0 => print!("{}", output),
                    _ => println!("{}", json!({"error":if search {"Movie search timed out. Try again."} else {"Task-tick is not responding."}})),
                }
            }
            Err(_) => {
                println!("{{\"error\":\"Open Task-tick first\"}}");
                std::process::exit(1)
            }
        }
        return;
    }
    tauri::Builder::default().plugin(tauri_plugin_updater::Builder::new().build()).plugin(tauri_plugin_single_instance::init(|app,_,_|{if let Some(w)=app.get_webview_window("main"){w.show().ok();w.set_focus().ok();}}))
 .invoke_handler(tauri::generate_handler![get_state,save_state,activate_account,get_reminders,set_reminders,set_search_session,check_update,install_update])
 .setup(|app|{
  let dir=app.path().app_data_dir()?;std::fs::create_dir_all(&dir)?;std::fs::set_permissions(&dir,std::fs::Permissions::from_mode(0o700))?;
  let db=Connection::open(dir.join("tick.sqlite3"))?;db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS accounts(id TEXT PRIMARY KEY,value TEXT NOT NULL); CREATE TABLE IF NOT EXISTS reminders(account TEXT PRIMARY KEY,enabled INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS notified(account TEXT NOT NULL,id TEXT NOT NULL,due_at TEXT NOT NULL,PRIMARY KEY(account,id));")?;
  app.manage(Store{db:Mutex::new(db),active:Mutex::new(None),notification:Mutex::new(None),search_session:Mutex::new(None)});
  if std::env::args().any(|a|a=="--background"){if let Some(window)=app.get_webview_window("main"){window.hide().ok();}}
  let show=MenuItem::with_id(app,"show","Open Task-tick",true,None::<&str>)?;let quit=MenuItem::with_id(app,"quit","Quit",true,None::<&str>)?;let menu=Menu::with_items(app,&[&show,&quit])?;
  TrayIconBuilder::with_id("tick-and-done").icon(tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))?).tooltip("Task-tick").menu(&menu).on_menu_event(|app,event|{if event.id.as_ref()=="quit"{app.exit(0)}else if let Some(w)=app.get_webview_window("main"){w.show().ok();w.set_focus().ok();}}).build(app)?;
  let path=socket_path();if path.exists(){std::fs::remove_file(&path)?}let listener=UnixListener::bind(&path)?;std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o600))?;let handle=app.handle().clone();
  sidebar_changed();
  let reminders=app.handle().clone();std::thread::spawn(move||loop{std::thread::sleep(std::time::Duration::from_secs(30));let _=notify_due(&reminders.state::<Store>());});
  std::thread::spawn(move || serve_sidebar(listener, handle));
  Ok(())
 }).on_window_event(|window,event|{if let tauri::WindowEvent::CloseRequested{api,..}=event{api.prevent_close();window.hide().ok();}})
 .run(tauri::generate_context!()).expect("Unable to start Task-tick");
}

#[cfg(test)]
mod tests {
    use super::*;
    fn store() -> Store {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE accounts(id TEXT PRIMARY KEY,value TEXT NOT NULL); CREATE TABLE reminders(account TEXT PRIMARY KEY,enabled INTEGER NOT NULL); CREATE TABLE notified(account TEXT,id TEXT,due_at TEXT,PRIMARY KEY(account,id));")
            .unwrap();
        Store {
            db: Mutex::new(db),
            active: Mutex::new(Some("account-a".into())),
            notification: Mutex::new(None),
            search_session: Mutex::new(None),
        }
    }
    #[test]
    fn sidebar_watches_are_bounded_and_disconnect_on_exit() {
        use std::io::Read;
        let mut watches = Vec::new();
        let mut peers = Vec::new();
        for _ in 0..12 {
            let (watch, peer) = UnixStream::pair().unwrap();
            watch_lifetime(&mut watches, watch);
            peers.push(peer);
        }
        assert_eq!(watches.len(), 8);
        peers.clear();
        let (watch, mut peer) = UnixStream::pair().unwrap();
        watch_lifetime(&mut watches, watch);
        assert_eq!(watches.len(), 1);
        drop(watches);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
    #[test]
    fn sidebar_receipt_matches_committed_version_over_socket() {
        let store = store();
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        let response = ipc(&store, json!({"action":"add","expectedAccount":"account-a",
                                         "kind":"todo","title":"Plan a walk"}));
        write_ipc_response(&mut sender, response);
        let mut line = String::new();
        BufReader::new(receiver).read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["_version"], 1);
        assert_eq!(reply, ipc(&store, json!({"action":"state"})).unwrap());
    }
    #[test]
    fn catch_up_skips_only_identical_committed_state() {
        let store = store();
        let account = "account-a";
        assert!(write_active(&store, account, empty()).unwrap());
        let original = read_active(&store, account).unwrap();
        assert_eq!(original["_version"], 1);
        let writes = store.db.lock().unwrap().total_changes();
        assert!(!write_active(&store, account, original.clone()).unwrap());
        assert_eq!(store.db.lock().unwrap().total_changes(), writes);
        for (key, value) in [
            ("cursor", json!(42)),
            ("history", json!([{"id":"history"}])),
            ("confirmedItems", json!([])),
            ("outbox", json!([{"id":"pending"}])),
            ("outbox", json!([])),
        ] {
            let mut next = read_active(&store, account).unwrap();
            let version = next["_version"].as_u64().unwrap();
            next[key] = value;
            assert!(write_active(&store, account, next.clone()).unwrap());
            next["_version"] = json!(version + 1);
            assert_eq!(read_active(&store, account).unwrap(), next);
        }
        assert_eq!(
            write_active(&store, account, original).unwrap_err(),
            "Concurrent update; retry"
        );
    }

    #[test]
    fn desktop_retry_keeps_sidebar_edit_and_rejects_inactive_accounts() {
        let store = store();
        let account = "account-a";
        let stale = read_active(&store, account).unwrap();
        ipc(
            &store,
            json!({"action":"add","expectedAccount":account,"kind":"todo","title":"From sidebar"}),
        )
        .unwrap();
        assert_eq!(
            write_active(&store, account, stale).unwrap_err(),
            "Concurrent update; retry"
        );
        let mut latest = read_active(&store, account).unwrap();
        assert_eq!(latest["items"][0]["title"], "From sidebar");
        let pending = latest["outbox"].clone();
        assert_eq!(pending.as_array().unwrap().len(), 1);
        *store.active.lock().unwrap() = Some("account-b".into());
        assert!(write_active(&store, account, latest.clone()).is_err());
        assert_eq!(read_active(&store, "account-b").unwrap(), empty());
        *store.active.lock().unwrap() = Some(account.into());
        latest["items"][0]["title"] = json!("From desktop");
        assert!(write_active(&store, account, latest).unwrap());
        let saved = read_active(&store, account).unwrap();
        assert_eq!(saved["items"][0]["title"], "From desktop");
        assert_eq!(saved["outbox"], pending);
        assert_eq!(saved["_version"], 2);
        assert!(!write_active(&store, account, saved).unwrap());
    }

    #[test]
    fn stale_storage_reads_and_writes_are_rejected() {
        let store = store();
        assert!(read_active(&store, "account-a").is_ok());
        assert!(write_active(&store, "account-a", empty()).is_ok());
        *store.active.lock().unwrap() = Some("account-b".into());
        assert!(read_active(&store, "account-a").is_err());
        assert!(write_active(&store, "account-a", empty()).is_err());
        *store.active.lock().unwrap() = None;
        assert!(read_active(&store, "account-b").is_err());
    }
    #[test]
    fn movie_identity_is_preserved_and_duplicates_do_not_enqueue() {
        let store = store();
        let first=ipc(&store,json!({"action":"add","expectedAccount":"account-a","kind":"movie","title":"Sample film","tmdbId":123,"mediaType":"movie","poster":"/sample.jpg"})).unwrap();
        assert_eq!(first["items"][0]["tmdbId"], 123);
        assert_eq!(first["items"][0]["poster"], "/sample.jpg");
        let again=ipc(&store,json!({"action":"add","expectedAccount":"account-a","kind":"movie","title":"Same film","tmdbId":123,"mediaType":"movie"})).unwrap();
        assert_eq!(again["existingId"], first["items"][0]["id"]);
        let saved = ipc(&store, json!({"action":"state"})).unwrap();
        assert_eq!(saved["outbox"].as_array().unwrap().len(), 1);
        assert!(ipc(
            &store,
            json!({"action":"search","expectedAccount":"other","query":"Film"})
        )
        .is_err());
        assert!(ipc(
            &store,
            json!({"action":"search","expectedAccount":"account-a","query":"Film"})
        )
        .is_err());
    }
    #[test]
    fn sidebar_completion_queues_parent_and_children_atomically() {
        let store = store();
        let parent = ipc(
            &store,
            json!({"action":"add","expectedAccount":"account-a","kind":"todo","title":"Parent"}),
        )
        .unwrap();
        let id = parent["items"][0]["id"].clone();
        let mut state = parent.clone();
        let mut child = state["items"][0].clone();
        child["id"] = json!(uuid::Uuid::new_v4().to_string());
        child["parentId"] = id.clone();
        state["items"].as_array_mut().unwrap().push(child);
        save_loaded(&store.db.lock().unwrap(), "account-a", &mut state).unwrap();
        let result = ipc(
            &store,
            json!({"action":"toggle","expectedAccount":"account-a","kind":"todo","id":id}),
        )
        .unwrap();
        assert!(result["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["done"] == true));
        assert_eq!(result["outbox"].as_array().unwrap().len(), 3);
        assert_eq!(
            load(&store.db.lock().unwrap(), "account-a").unwrap()["items"],
            result["items"]
        );
    }
    #[test]
    fn signed_out_and_other_accounts_cannot_read_retained_sidebar_data() {
        let store = store();
        ipc(
            &store,
            json!({"action":"add","expectedAccount":"account-a","kind":"todo","title":"Private"}),
        )
        .unwrap();
        *store.active.lock().unwrap() = None;
        assert!(ipc(&store, json!({"action":"state"})).is_err());
        *store.active.lock().unwrap() = Some("account-b".into());
        assert_eq!(
            ipc(&store, json!({"action":"state"})).unwrap()["items"],
            json!([])
        );
    }
    #[test]
    fn stale_sidebar_commands_cannot_cross_accounts() {
        let store = store();
        let old = ipc(&store, json!({"action":"state"})).unwrap();
        assert_eq!(old["_account"], "account-a");
        *store.active.lock().unwrap() = Some("account-b".into());
        assert!(ipc(&store, json!({"action":"add","expectedAccount":old["_account"],"kind":"todo","title":"Private A title"})).is_err());
        assert!(ipc(
            &store,
            json!({"action":"add","kind":"todo","title":"Unbound command"})
        )
        .is_err());
        assert_eq!(
            load(&store.db.lock().unwrap(), "account-b").unwrap()["items"],
            json!([])
        );
        let new = ipc(&store, json!({"action":"state"})).unwrap();
        let saved = ipc(&store, json!({"action":"add","expectedAccount":new["_account"],"kind":"todo","title":"B task"})).unwrap();
        assert_eq!(saved["items"][0]["title"], "B task");
        assert_eq!(saved["_account"], "account-b");
    }

    #[derive(Default)]
    struct RecordedNotifications {
        shown: Mutex<Vec<String>>,
        closed: Mutex<Vec<u32>>,
        fail: Mutex<bool>,
    }
    impl Notifications for RecordedNotifications {
        fn show(&self, _: u32, title: &str) -> Result<u32, String> {
            if *self.fail.lock().unwrap() {
                return Err("Delivery unavailable".into());
            }
            self.shown.lock().unwrap().push(title.into());
            Ok(42)
        }
        fn close(&self, id: u32) -> Result<(), String> {
            self.closed.lock().unwrap().push(id);
            Ok(())
        }
    }
    #[test]
    fn reminders_retry_failures_summarize_once_and_clear_on_account_change() {
        let store = store();
        let notifications = RecordedNotifications::default();
        let due = Utc::now() - chrono::Duration::minutes(1);
        let mut state = json!({"items":[{"id":"one","title":"First","done":false,"deletedAt":null,"dueAt":due.to_rfc3339()},{"id":"two","title":"Second","done":false,"deletedAt":null,"dueAt":due.to_rfc3339()},{"id":"done","title":"Already done","done":true,"deletedAt":null,"dueAt":due.to_rfc3339()}],"outbox":[],"history":[],"cursor":0});
        save_loaded(&store.db.lock().unwrap(), "account-a", &mut state).unwrap();
        notify_due_with(&store, &notifications).unwrap();
        assert!(
            notifications.shown.lock().unwrap().is_empty(),
            "Disabled desktop must stay quiet"
        );
        store
            .db
            .lock()
            .unwrap()
            .execute("INSERT INTO reminders VALUES('account-a',1)", [])
            .unwrap();
        *notifications.fail.lock().unwrap() = true;
        assert!(notify_due_with(&store, &notifications).is_err());
        assert_eq!(
            store
                .db
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM notified", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        *notifications.fail.lock().unwrap() = false;
        notify_due_with(&store, &notifications).unwrap();
        notify_due_with(&store, &notifications).unwrap();
        assert_eq!(
            *notifications.shown.lock().unwrap(),
            vec!["2 unfinished tasks are due"]
        );
        change_account(&store, Some("account-b".into()), &notifications).unwrap();
        assert_eq!(*notifications.closed.lock().unwrap(), vec![42]);
        notify_due_with(&store, &notifications).unwrap();
        assert_eq!(notifications.shown.lock().unwrap().len(), 1);
    }
    #[test]
    #[ignore = "requires an authorized live desktop notification service"]
    fn desktop_notification_service_roundtrip() {
        let notifications = DbusNotifications;
        let id = notifications.show(0, "Task-tick reminder check").unwrap();
        assert!(id > 0);
        notifications.close(id).unwrap();
    }
}
