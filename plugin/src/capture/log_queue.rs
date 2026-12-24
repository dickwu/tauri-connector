//! Lines for one of this run's logs, from code that must not wait for the file:
//! an event listener runs wherever the app emits, often on its main thread.
use crate::state::LogWriter;
use serde::Serialize;
use std::sync::{Arc, Mutex};

pub(super) struct LogQueue<T> {
    writer: Arc<tokio::sync::Mutex<LogWriter>>,
    waiting: Mutex<Vec<T>>,
}

impl<T: Serialize + Send + 'static> LogQueue<T> {
    pub(super) fn new(writer: Arc<tokio::sync::Mutex<LogWriter>>) -> Arc<Self> {
        Arc::new(Self {
            writer,
            waiting: Mutex::default(),
        })
    }

    pub(super) fn push(self: &Arc<Self>, lines: impl IntoIterator<Item = T>) {
        let write = {
            let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
            let idle = waiting.is_empty();
            waiting.extend(lines);
            idle && !waiting.is_empty()
        };
        if write {
            let queue = self.clone();
            tauri::async_runtime::spawn(async move { queue.flush().await });
        }
    }

    /// Write what is waiting; a reader calls this first to see every line
    /// pushed so far. Taking the writer before the lines keeps their order.
    pub(super) async fn flush(&self) {
        let mut writer = self.writer.lock().await;
        let lines = std::mem::take(&mut *self.waiting.lock().unwrap_or_else(|e| e.into_inner()));
        writer.append(&lines);
    }
}
