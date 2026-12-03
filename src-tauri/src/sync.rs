//! Keep open windows in sync with edits made by the CLI or another process.
//!
//! The watcher observes the data files rather than sharing mutable state between
//! processes. A short debounce absorbs the temporary-file rename and the backup
//! writes that accompany one save.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};

use crate::ledger;
use crate::state::AppState;
use crate::store;

struct DataWatcher {
    last_emit: Mutex<Instant>,
}

/// 库文件本身，以及 WAL 模式下的预写日志。
///
/// 数据从 `stockpot.json` 搬进 SQLite 之后，这里还盯着那个 JSON，于是 CLI 改完
/// 库、GUI 一点动静都没有——`stockpot.json` 早就被改名成 `.migrated`，事件永远
/// 不会来。WAL 模式下新写入先落 `-wal`，主库文件的 mtime 要等 checkpoint 才动，
/// 所以两个都得算。
fn is_data_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "stockpot.db" || name == "stockpot.db-wal")
}

/// Watch the ledger document and the SQLite store. The watcher lives for the
/// app's life; events are emitted to every webview, which then re-reads the data.
pub fn start(app: &AppHandle) {
    let dir = store::data_dir(app);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        log::warn!("cannot watch data directory: {err}");
        return;
    }
    let app_for_events = app.clone();
    let dir_for_events = dir.clone();
    let watcher = notify::recommended_watcher(move |result: Result<notify::Event, notify::Error>| {
        let Ok(event) = result else { return };
        if !matches!(event.kind, notify::EventKind::Modify(_) | notify::EventKind::Create(_)) {
            return;
        }
        let ledger_changed = event.paths.iter().any(|path| path.file_name().is_some_and(|name| name == "ledger.json"));
        let data_changed = event.paths.iter().any(|path| is_data_file(path));
        if !ledger_changed && !data_changed { return; }
        let app = app_for_events.clone();
        let dir = dir_for_events.clone();
        tauri::async_runtime::spawn(async move {
            // Writes are atomic renames followed by backup rotation. Wait for
            // the complete document before loading it.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let state = app.state::<DataWatcher>();
            let mut last = state.last_emit.lock().unwrap();
            if last.elapsed() < Duration::from_millis(180) { return; }
            *last = Instant::now();
            drop(last);
            if ledger_changed {
                // 自己刚写完、窗口也已经画出来的那一次不要回推：命令的返回值已经把
                // 新账本交给窗口了，再解析一遍几 MB 的 JSON、再整份推回前端、再整页
                // 重渲染一次，等于每存一次白干两回——「保存发卡」大半来自这里。
                let state = app.state::<ledger::LedgerState>();
                let path = dir.join("ledger.json");
                let ours = std::fs::read(&path)
                    .map(|bytes| !state.needs_broadcast(ledger::hash_bytes(&bytes)))
                    .unwrap_or(false);
                if !ours {
                    let ledger = ledger::load(&dir);
                    let _ = app.emit("ledger-changed", ledger);
                }
            }
            if data_changed {
                let data = store::read_data_file(&dir);
                let app_state = app.state::<AppState>();
                // 和上面同一个道理：自己刚保存的那一轮，库里的内容和内存里的一模
                // 一样，没必要再序列化一遍、再让两扇窗各重渲染一次。比内容而不是
                // 比时间戳，跨进程写进来的才能可靠地认出来。
                let unchanged = {
                    let current = app_state.data.lock().unwrap();
                    serde_json::to_value(&*current).ok() == serde_json::to_value(&data).ok()
                };
                if unchanged {
                    return;
                }
                *app_state.data.lock().unwrap() = data;
                let payload = app_state.payload();
                // 行情面板听 snapshot、设置窗听 app-payload，两个都发一份，
                // 免得同一笔改动在一边生效、另一边要等下一次轮询。
                let _ = app.emit("snapshot", payload.clone());
                let _ = app.emit("app-payload", payload.clone());
                let _ = app.emit("settings-changed", payload);
            }
        });
    });
    match watcher {
        Ok(mut watcher) => {
            use notify::Watcher;
            if let Err(err) = watcher.watch(&dir, notify::RecursiveMode::NonRecursive) {
                log::warn!("cannot watch {}: {err}", dir.display());
                return;
            }
            app.manage(watcher);
        }
        Err(err) => log::warn!("cannot create data watcher: {err}"),
    }
}

/// The paths observed by the watcher, kept small and testable.
pub fn watched_paths(dir: &Path) -> Vec<PathBuf> {
    vec![dir.join("ledger.json"), store::db_path(dir)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watches_both_documents() {
        let dir = Path::new("/tmp/stockpot");
        let paths = watched_paths(dir);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().any(|p| p.ends_with("ledger.json")));
        assert!(paths.iter().any(|p| p.ends_with("stockpot.db")));
    }

    #[test]
    fn recognises_the_store_and_its_wal() {
        assert!(is_data_file(Path::new("/data/stockpot.db")));
        assert!(is_data_file(Path::new("/data/stockpot.db-wal")));
        // 读操作会碰 -shm，把它算进来等于自己吵自己
        assert!(!is_data_file(Path::new("/data/stockpot.db-shm")));
        assert!(!is_data_file(Path::new("/data/stockpot.json")));
    }
}
