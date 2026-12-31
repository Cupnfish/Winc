//! 语言服务器给出的可运行项（`experimental/runnables`）：在 `fn main`、测试等位置显示运行按钮，
//! 点击后保存未保存的文件，在终端标签中按服务器给出的参数运行。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use winc_config::RunConfig;
use winc_lsp::{
    InteractiveRequest, InteractiveResponse, Request, Response, Runnable, RunnableArgs,
};

use super::features::{Feature, Part};
use super::*;

/// 编辑后等待请求可运行项的时长（毫秒，300）。
///
/// 与折叠范围相同：合并连续输入，等文档停稳后再查询。
const RUNNABLE_DELAY: Duration = Duration::from_millis(300);

/// 请求失败后的首次重试间隔（毫秒，500）。
///
/// 服务器索引期间会拒绝请求；停稳后按此间隔倍增重试，直到成功或文档改变。
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// 重试间隔的上限（秒，2）。
const RETRY_MAX: Duration = Duration::from_secs(2);

/// 可运行项的请求状态。
#[derive(Default)]
pub(super) struct RunnableState {
    /// 最近观察到的文档和版本。
    seen: Option<(DocumentId, u64)>,
    /// 发出请求的时间。
    due: Option<Instant>,
    /// 最近一次请求失败后的重试次数。
    retries: u32,
    /// 下次重试不早于此时。
    retry_after: Option<Instant>,
    /// 各文档的行和可运行项，按行排序；版本已变时不再显示。
    items: HashMap<DocumentId, (u64, Vec<Runnable>)>,
}

impl App {
    /// 当前文档在新版本上停稳后请求可运行项。
    pub(super) fn lsp_runnable_tick(&mut self, now: Instant) -> Option<Instant> {
        let doc = self.editor.active()?;
        let key = (doc.id, doc.revision);
        let state = &mut self.lsp.runnables;
        if state.seen != Some(key) {
            state.seen = Some(key);
            state.due = Some(now + RUNNABLE_DELAY);
        }
        let mut due = state.due?;
        if let Some(after) = state.retry_after {
            due = due.max(after);
            state.due = Some(due);
        }
        if now < due {
            return Some(due);
        }
        state.due = None;
        self.request_lsp(Feature::Runnables, |_, caps| {
            caps.interactive
                .runnables
                .then_some(Request::Interactive(InteractiveRequest::Runnables))
        });
        None
    }

    /// 接收服务器对文档 `id` 在版本 `revision` 上的可运行项应答。
    pub(super) fn lsp_runnables_result(&mut self, pending: &features::Pending, part: Part) {
        let id = pending.doc;
        let revision = pending.revision;
        let Some(doc) = self.editor.document(id) else {
            return;
        };
        let current = doc.revision == revision;
        if features::retryable(&part.result) {
            if current {
                let state = &mut self.lsp.runnables;
                state.retries += 1;
                let shift = state.retries.saturating_sub(1).min(2);
                let delay = (RETRY_DELAY * (1 << shift)).min(RETRY_MAX);
                state.retry_after = Some(Instant::now() + delay);
                state.seen = None;
                state.due = None;
            }
            return;
        }
        let Part { key, result, .. } = part;
        let Ok(Response::Interactive(InteractiveResponse::Runnables(items))) = result else {
            return;
        };
        if !current {
            return;
        }
        let uri = self
            .lsp
            .sessions
            .get(&key)
            .and_then(|session| session.documents.get(&id))
            .map(|record| record.uri.clone());
        let mut items: Vec<Runnable> = items
            .into_iter()
            .filter(|item| uri.as_deref().is_none_or(|uri| uri == item.uri))
            .collect();
        items.sort_by_key(|item| item.line);
        let state = &mut self.lsp.runnables;
        state.retries = 0;
        state.retry_after = None;
        state.items.insert(id, (revision, items));
        self.request_redraw();
    }

    /// 文档不再与服务器关联时丢弃其可运行项。
    pub(super) fn forget_lsp_runnables(&mut self, id: DocumentId) {
        let state = &mut self.lsp.runnables;
        state.items.remove(&id);
        if state.seen.is_some_and(|(seen, _)| seen == id) {
            state.seen = None;
            state.due = None;
            state.retries = 0;
            state.retry_after = None;
        }
    }

    /// 文档 `id` 第 `line` 行上的可运行项；文档版本已变或该行没有可运行项时为 `None`。
    pub(crate) fn runnable_for_line(&self, id: DocumentId, line: usize) -> Option<&Runnable> {
        let doc = self.editor.document(id)?;
        let (revision, items) = self.lsp.runnables.items.get(&id)?;
        if *revision != doc.revision {
            return None;
        }
        items.iter().find(|item| item.line == line)
    }

    /// 当前文档第 `line` 行上的可运行项名称，供悬停提示使用。
    pub(crate) fn runnable_label(&self, line: usize) -> Option<String> {
        let doc = self.editor.active()?;
        self.runnable_for_line(doc.id, line)
            .map(|item| item.label.clone())
    }

    /// 运行当前文档第 `line` 行上的可运行项：保存未保存的文件，在终端标签里执行。
    ///
    /// 返回是否找到了该行的可运行项并已开始处理；保存失败时不运行。
    pub(in crate::app) fn run_runnable(&mut self, line: usize) -> bool {
        let Some(doc) = self.editor.active() else {
            return false;
        };
        let Some(item) = self.runnable_for_line(doc.id, line).cloned() else {
            return false;
        };
        let Some((folder, config)) = self.runnable_config(&item) else {
            return false;
        };
        let dirty: Vec<DocumentId> = (self.editor.documents.iter())
            .filter(|doc| doc.path.is_some() && doc.is_dirty())
            .map(|doc| doc.id)
            .collect();
        if !(dirty.into_iter()).all(|id| self.write_document(id, None, true)) {
            return true;
        }
        self.start_run(crate::app::terminal::run::RunEntry::new(folder, config));
        true
    }

    /// 把可运行项转换成运行配置及其所属目录。
    fn runnable_config(&self, item: &Runnable) -> Option<(PathBuf, RunConfig)> {
        let (command, args, cwd, environment) = match &item.args {
            RunnableArgs::Cargo {
                cargo_args,
                executable_args,
                cwd,
                override_cargo,
                environment,
            } => {
                let command = override_cargo.clone().unwrap_or_else(|| "cargo".to_owned());
                let mut args = cargo_args.clone();
                if !executable_args.is_empty() {
                    args.push("--".to_owned());
                    args.extend(executable_args.iter().cloned());
                }
                (command, args, cwd.clone(), environment)
            }
            RunnableArgs::Shell {
                program,
                args,
                cwd,
                environment,
            } => (program.clone(), args.clone(), cwd.clone(), environment),
        };
        let root = self.editor.root().map(Path::to_path_buf).or_else(|| {
            let doc = self.editor.active()?;
            let parent = doc.path.as_deref()?.parent()?;
            (!parent.as_os_str().is_empty()).then(|| parent.to_path_buf())
        });
        let (folder, cwd) = match cwd.filter(|cwd| !cwd.is_empty()) {
            Some(cwd) => {
                let path = PathBuf::from(&cwd);
                if path.is_absolute() {
                    (path, None)
                } else {
                    (root?, Some(cwd))
                }
            }
            None => (root?, None),
        };
        let config = RunConfig {
            name: item.label.clone(),
            command,
            args,
            cwd,
            env: environment.clone(),
            ..RunConfig::default()
        };
        Some((folder, config))
    }
}
