//! Application core module
//!
//! This module contains the main application logic, including:
//! - `App`: The main application struct
//! - `state`: State types for different views
//! - `handler`: Input event handling

pub mod handler;
pub mod state;

use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::error::AppResult;
use crate::event::poll_key;
use crate::model::{FlakeInput, GitInput, InputName, StatusMessage, UpdateStatus};
use crate::service::{GitService, NixService};
use crate::tui::Tui;
use crate::ui::render;

pub use handler::Action;
pub use state::{AppState, ChangelogLoadedData, ChangelogState, ListMode, ListState, TaskResult};

/// Main application struct
pub struct App {
    /// Path to the flake
    flake_path: PathBuf,
    /// Current state
    state: AppState,
    /// Nix service
    nix: NixService,
    /// Git service
    git: GitService,
    /// Cancellation token for async operations
    cancel_token: CancellationToken,
    /// Status message to display
    status_message: Option<StatusMessage>,
    /// Tick count for animations
    tick_count: u64,
    /// Channel for receiving task results
    task_rx: mpsc::UnboundedReceiver<TaskResult>,
    /// Channel for sending task results
    task_tx: mpsc::UnboundedSender<TaskResult>,
    /// Current update check run; statuses from older runs are ignored
    check_generation: u64,
    /// Cancels the current update check run when a newer one starts
    check_cancel: Option<CancellationToken>,
}

impl App {
    pub fn new(flake_path: PathBuf) -> Self {
        let cancel_token = CancellationToken::new();
        let (task_tx, task_rx) = mpsc::unbounded_channel();
        Self {
            flake_path,
            state: AppState::Loading,
            nix: NixService::new(cancel_token.clone()),
            git: GitService::new(cancel_token.clone()),
            cancel_token,
            status_message: None,
            tick_count: 0,
            task_rx,
            task_tx,
            check_generation: 0,
            check_cancel: None,
        }
    }

    pub async fn run(&mut self, tui: &mut Tui) -> AppResult<()> {
        self.spawn_load_flake();

        loop {
            if matches!(self.state, AppState::Quitting) {
                break;
            }

            if let Some(key) = poll_key(Duration::from_millis(16)) {
                self.handle_key(key).await;
            }

            if matches!(self.state, AppState::Quitting) {
                break;
            }

            tui.draw(|frame| self.render(frame))?;

            while let Ok(result) = self.task_rx.try_recv() {
                self.handle_task_result(result);
            }

            self.tick_count = self.tick_count.wrapping_add(1);

            if let Some(ref msg) = self.status_message {
                if msg.is_expired() {
                    self.status_message = None;
                }
            }
        }

        Ok(())
    }

    /// Render the application UI
    fn render(&mut self, frame: &mut ratatui::Frame) {
        match &mut self.state {
            AppState::Loading => {
                render::render_loading(frame, "Loading flake...", self.tick_count);
            }
            AppState::Error(msg) => {
                render::render_error(frame, msg);
            }
            AppState::List(list) => {
                render::render_list(frame, list, self.status_message.as_ref(), self.tick_count);
            }
            AppState::LoadingChangelog(list) => {
                render::render_list(frame, list, self.status_message.as_ref(), self.tick_count);
            }
            AppState::Changelog(cs) => {
                render::render_changelog(frame, cs.as_mut(), self.status_message.as_ref());
            }
            AppState::Quitting => {}
        }
    }

    /// Handle a key event
    async fn handle_key(&mut self, key: crossterm::event::KeyEvent) {
        let action = handler::handle_key(&mut self.state, key);
        self.execute_action(action).await;
    }

    async fn execute_action(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::Quit => {
                self.cancel_token.cancel();
                self.state = AppState::Quitting;
            }
            Action::CancelAndQuit => {
                self.cancel_token.cancel();
                self.state = AppState::Quitting;
            }
            Action::UpdateSelected(names) => {
                debug!(inputs = ?names, "Updating selected inputs");
                self.status_message = Some(StatusMessage::info(format!(
                    "Updating {} input(s)...",
                    names.len()
                )));
                if let AppState::List(list) = &mut self.state {
                    for name in &names {
                        list.update_statuses
                            .insert(name.clone(), UpdateStatus::Updating);
                    }
                    let path = list.flake.path.clone();
                    self.spawn_update(path, names);
                }
            }
            Action::UpdateAll => {
                debug!("Updating all inputs");
                self.status_message = Some(StatusMessage::info("Updating all inputs..."));
                if let AppState::List(list) = &mut self.state {
                    for input in &list.flake.inputs {
                        if let Ok(name) = InputName::new(input.name()) {
                            list.update_statuses.insert(name, UpdateStatus::Updating);
                        }
                    }
                    let path = list.flake.path.clone();
                    self.spawn_update_all(path);
                }
            }
            Action::Refresh => {
                self.status_message = Some(StatusMessage::info("Refreshing..."));
                self.spawn_load_flake();
            }
            Action::OpenChangelog { input } => {
                if let AppState::List(list) = &self.state {
                    let mut parent = list.clone();
                    parent.mode = ListMode::Idle;
                    self.status_message = Some(StatusMessage::info("Loading commit history..."));
                    self.state = AppState::LoadingChangelog(parent);
                    self.spawn_load_changelog(input);
                }
            }
            Action::CloseChangelog => {
                self.close_changelog();
            }
            Action::ConfirmLock {
                input_name,
                lock_url,
            } => {
                debug!(input = %input_name, "Locking to commit");
                if let AppState::Changelog(cs) = &self.state {
                    if let Some(target) = cs.lock_target() {
                        if let Some(commit) = cs.data.commits.get(target.commit_idx()) {
                            self.status_message = Some(StatusMessage::info(format!(
                                "Locking {} to {}...",
                                input_name,
                                commit.short_sha()
                            )));
                        }
                    }
                    self.spawn_lock(
                        cs.parent_list.flake.path.clone(),
                        input_name.into_string(),
                        lock_url.into_string(),
                    );
                }
            }
            Action::ShowWarning(msg) => {
                self.status_message = Some(StatusMessage::warning(msg));
            }
        }
    }

    fn handle_task_result(&mut self, result: TaskResult) {
        match result {
            TaskResult::FlakeLoaded(Ok(flake)) => {
                let inputs: Vec<GitInput> = flake
                    .inputs
                    .iter()
                    .filter_map(|input| match input {
                        FlakeInput::Git(git_input) => Some(git_input.clone()),
                        _ => None,
                    })
                    .collect();
                if let AppState::List(list) = &mut self.state {
                    list.update_flake(flake);
                } else {
                    self.state = AppState::List(ListState::new(flake));
                }
                self.status_message = None;
                self.spawn_check_updates(inputs);
            }
            TaskResult::FlakeLoaded(Err(e)) => {
                warn!(error = %e, "Failed to load flake");
                if let AppState::List(list) = &mut self.state {
                    // A reload failed: keep the list we already have.
                    list.mode = ListMode::Idle;
                    self.status_message = Some(StatusMessage::error(format!(
                        "Failed to reload flake: {}",
                        e
                    )));
                } else {
                    self.state = AppState::Error(format!("Failed to load flake: {}", e));
                }
            }
            TaskResult::UpdateComplete(Ok(())) => {
                self.status_message = Some(StatusMessage::success("Update complete"));
                if let AppState::List(list) = &mut self.state {
                    list.clear_selection();
                    list.update_statuses
                        .retain(|_, status| !matches!(status, UpdateStatus::Updating));
                }
                self.spawn_load_flake();
            }
            TaskResult::UpdateComplete(Err(e)) => {
                warn!(error = %e, "Update failed");
                self.status_message = Some(StatusMessage::error(format!("Update failed: {}", e)));
                if let AppState::List(list) = &mut self.state {
                    list.mode = ListMode::Idle;
                    list.update_statuses
                        .retain(|_, status| !matches!(status, UpdateStatus::Updating));
                }
            }
            TaskResult::ChangelogLoaded(result) => match *result {
                Ok(data) => {
                    // Use the live list, which kept receiving statuses while loading.
                    if let AppState::LoadingChangelog(list) =
                        std::mem::replace(&mut self.state, AppState::Loading)
                    {
                        self.state = AppState::Changelog(Box::new(ChangelogState::new(
                            data.input, data.data, list,
                        )));
                        self.status_message = None;
                    }
                }
                Err(e) => {
                    warn!(error = %e, "Failed to load changelog");
                    self.status_message = Some(StatusMessage::error(format!(
                        "Failed to load commit history: {}",
                        e
                    )));
                    if let AppState::LoadingChangelog(list) =
                        std::mem::replace(&mut self.state, AppState::Loading)
                    {
                        self.state = AppState::List(list);
                    }
                }
            },
            TaskResult::LockComplete(Ok(())) => {
                self.status_message = Some(StatusMessage::success("Locked successfully"));
                if let AppState::Changelog(cs) =
                    std::mem::replace(&mut self.state, AppState::Loading)
                {
                    let mut list = cs.parent_list;
                    list.mode = ListMode::Refreshing;
                    self.state = AppState::List(list);
                }
                self.spawn_load_flake();
            }
            TaskResult::LockComplete(Err(e)) => {
                warn!(error = %e, "Lock failed");
                self.status_message = Some(StatusMessage::error(format!("Lock failed: {}", e)));
                if let AppState::Changelog(cs) = &mut self.state {
                    cs.hide_confirm();
                }
            }
            TaskResult::InputStatus {
                generation,
                name,
                status,
            } => {
                if generation != self.check_generation {
                    return;
                }
                let list = match &mut self.state {
                    AppState::List(list) | AppState::LoadingChangelog(list) => list,
                    AppState::Changelog(cs) => &mut cs.parent_list,
                    _ => return,
                };
                list.update_statuses.insert(name, status);
            }
        }
    }

    fn spawn_load_flake(&self) {
        let nix = self.nix.clone();
        let path = self.flake_path.clone();
        let tx = self.task_tx.clone();

        tokio::spawn(async move {
            let result = nix.load_metadata(&path).await;
            let _ = tx.send(TaskResult::FlakeLoaded(result));
        });
    }

    fn spawn_update(&self, path: PathBuf, names: Vec<InputName>) {
        let nix = self.nix.clone();
        let tx = self.task_tx.clone();

        tokio::spawn(async move {
            let names: Vec<String> = names.into_iter().map(InputName::into_string).collect();
            let result = nix.update_inputs(&path, &names).await;
            let _ = tx.send(TaskResult::UpdateComplete(result));
        });
    }

    fn spawn_update_all(&self, path: PathBuf) {
        let nix = self.nix.clone();
        let tx = self.task_tx.clone();

        tokio::spawn(async move {
            let result = nix.update_all(&path).await;
            let _ = tx.send(TaskResult::UpdateComplete(result));
        });
    }

    fn spawn_load_changelog(&self, input: GitInput) {
        let git = self.git.clone();
        let tx = self.task_tx.clone();

        tokio::spawn(async move {
            let result = git.get_changelog(&input).await;
            let _ = tx.send(TaskResult::ChangelogLoaded(Box::new(
                result.map(|data| ChangelogLoadedData { input, data }),
            )));
        });
    }

    fn spawn_lock(&self, path: PathBuf, name: String, lock_url: String) {
        let nix = self.nix.clone();
        let tx = self.task_tx.clone();

        tokio::spawn(async move {
            let result = nix.lock_input(&path, &name, &lock_url).await;
            let _ = tx.send(TaskResult::LockComplete(result));
        });
    }

    fn spawn_check_updates(&mut self, inputs: Vec<GitInput>) {
        if let Some(previous) = self.check_cancel.take() {
            previous.cancel();
        }
        let cancel = self.cancel_token.child_token();
        self.check_cancel = Some(cancel.clone());
        self.check_generation += 1;

        let generation = self.check_generation;
        let git = self.git.with_cancel_token(cancel);
        let tx = self.task_tx.clone();

        tokio::spawn(async move {
            let _ = git
                .check_updates(&inputs, |name, status| {
                    let _ = tx.send(TaskResult::InputStatus {
                        generation,
                        name,
                        status,
                    });
                })
                .await;
        });
    }

    /// Close commit history and return to list
    fn close_changelog(&mut self) {
        if let AppState::Changelog(cs) = std::mem::replace(&mut self.state, AppState::Loading) {
            self.state = AppState::List(cs.parent_list);
        }
    }
}

#[cfg(test)]
mod tear_model {
    use super::*;
    use crate::model::{
        ChangelogData, Commit, FlakeData, GitRepo, GitRev, Owner, PathInput, RepoName,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tear_pbt::prelude::*;

    #[derive(Clone, Debug)]
    enum Act {
        Key(char),
        DeliverLoad(bool),
        /// Deliver one pending check result; the index picks which (old tasks included).
        DeliverCheck(usize),
        DeliverChangelog,
        DeliverLock(bool),
        DeliverUpdate(bool),
    }

    fn act_gen() -> Gen<Act> {
        gen::frequency([
            (
                6,
                gen::constant_from(['j', 'k', ' ', 'u', 'U', 'r', 'c', 'q', 'y', 'n'])
                    .map(Act::Key),
            ),
            (4, gen::constant_from(['c', ' ', 'y']).map(Act::Key)),
            (2, gen::bool_with_prob(0.8).map(Act::DeliverLoad)),
            (3, gen::usize_range(0..=3).map(Act::DeliverCheck)),
            (2, gen::constant(Act::DeliverChangelog)),
            (1, gen::bool().map(Act::DeliverLock)),
            (1, gen::bool().map(Act::DeliverUpdate)),
        ])
    }

    fn flake() -> FlakeData {
        let git = |n: &str| {
            FlakeInput::Git(GitInput::new(
                InputName::new(n).unwrap(),
                // Codeberg: lockable, and its changelog path honours cancellation (no network).
                GitRepo::codeberg(Owner::new("o").unwrap(), RepoName::new(n).unwrap()),
                None,
                GitRev::new("abc1234").unwrap(),
                0,
                String::new(),
            ))
        };
        FlakeData {
            path: PathBuf::from("/nonexistent/flake"),
            inputs: vec![
                git("a"),
                git("b"),
                FlakeInput::Path(PathInput { name: "p".into() }),
            ],
        }
    }

    fn changelog() -> ChangelogData {
        let commits = ["1111111", "2222222", "abc1234"]
            .iter()
            .map(|s| Commit {
                sha: s.to_string(),
                message: String::new(),
                author: String::new(),
                date: chrono::Utc::now(),
            })
            .collect();
        ChangelogData::new(commits, Some(2)).unwrap()
    }

    #[derive(Default)]
    struct Pending {
        loads: usize,
        /// Check results still to arrive: (load generation, input). Old check
        /// tasks are never cancelled, so earlier generations stay deliverable.
        checks: Vec<(u64, InputName)>,
        generation: u64,
        /// Inputs the current generation has already reported.
        reported: Vec<InputName>,
        changelog: Option<GitInput>,
        locks: usize,
        updates: usize,
    }

    fn nix_error() -> crate::error::AppError {
        crate::error::AppError::NixCommandFailed("transient".into())
    }

    /// Apply one step to the app, recording what is now in flight.
    async fn step(cx: &mut PropCx<'_>, app: &mut App, p: &mut Pending, act: Act) {
        let was_list = matches!(app.state, AppState::List(_));
        match act {
            Act::Key(c) => {
                let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
                let action = handler::handle_key(&mut app.state, key);
                match &action {
                    Action::Refresh => p.loads += 1,
                    Action::UpdateAll | Action::UpdateSelected(_) => p.updates += 1,
                    Action::ConfirmLock { .. } => {
                        prop_assert!(
                            p.locks == 0,
                            "lock-once: second lock while one is in flight"
                        );
                        p.locks += 1;
                    }
                    _ => {}
                }
                let opened = match &action {
                    Action::OpenChangelog { input } => Some(input.clone()),
                    _ => None,
                };
                app.execute_action(action).await;
                if let (Some(input), AppState::LoadingChangelog(_)) = (opened, &app.state) {
                    p.changelog = Some(input);
                }
            }
            Act::DeliverLoad(true) if p.loads > 0 => {
                p.loads -= 1;
                cx.collect("load-ok");
                app.handle_task_result(TaskResult::FlakeLoaded(Ok(flake())));
                p.generation = app.check_generation;
                p.reported.clear();
                for name in ["a", "b"] {
                    let name = InputName::new(name).unwrap();
                    p.checks.push((p.generation, name.clone()));
                    // check_updates reports Checking for every git input first.
                    app.handle_task_result(TaskResult::InputStatus {
                        generation: p.generation,
                        name,
                        status: UpdateStatus::Checking,
                    });
                }
            }
            Act::DeliverLoad(false) if p.loads > 0 => {
                p.loads -= 1;
                cx.collect("load-failed");
                app.handle_task_result(TaskResult::FlakeLoaded(Err(nix_error())));
                if was_list {
                    prop_assert!(
                        !matches!(app.state, AppState::Error(_)),
                        "refresh-failure-keeps-list: a failed reload replaced the list"
                    );
                }
            }
            Act::DeliverCheck(i) if !p.checks.is_empty() => {
                let (generation, name) = p.checks.remove(i % p.checks.len());
                if generation < p.generation {
                    cx.collect("stale-check-delivered");
                } else {
                    p.reported.push(name.clone());
                }
                // Each check run sees a different remote state: Behind(generation).
                app.handle_task_result(TaskResult::InputStatus {
                    generation,
                    name,
                    status: UpdateStatus::Behind(generation as usize),
                });
            }
            Act::DeliverChangelog if p.changelog.is_some() => {
                let input = p.changelog.take().unwrap();
                let data = ChangelogLoadedData {
                    input,
                    data: changelog(),
                };
                app.handle_task_result(TaskResult::ChangelogLoaded(Box::new(Ok(data))));
            }
            Act::DeliverLock(ok) if p.locks > 0 => {
                p.locks -= 1;
                p.loads += usize::from(ok);
                let result = if ok { Ok(()) } else { Err(nix_error()) };
                app.handle_task_result(TaskResult::LockComplete(result));
            }
            Act::DeliverUpdate(ok) if p.updates > 0 => {
                p.updates -= 1;
                p.loads += usize::from(ok);
                let result = if ok { Ok(()) } else { Err(nix_error()) };
                app.handle_task_result(TaskResult::UpdateComplete(result));
            }
            _ => {}
        }
    }

    fn names_with(
        statuses: &std::collections::HashMap<InputName, UpdateStatus>,
        pred: impl Fn(&UpdateStatus) -> bool,
    ) -> Vec<&str> {
        statuses
            .iter()
            .filter(|(_, status)| pred(status))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Invariants, checked whenever the list is on screen.
    fn check(app: &App, p: &Pending) {
        let AppState::List(list) = &app.state else {
            return;
        };
        let statuses = &list.update_statuses;
        let current_pending = p.checks.iter().any(|(g, _)| *g == p.generation);
        if !current_pending && p.loads == 0 {
            let stuck = names_with(statuses, |s| matches!(s, UpdateStatus::Checking));
            prop_assert!(
                stuck.is_empty(),
                "no-stuck-checking: {:?} still Checking",
                stuck
            );
        }
        if p.updates == 0 {
            let stuck = names_with(statuses, |s| matches!(s, UpdateStatus::Updating));
            prop_assert!(
                stuck.is_empty(),
                "no-stuck-updating: {:?} still Updating",
                stuck
            );
        }
        if p.loads == 0 {
            for name in &p.reported {
                if let Some(UpdateStatus::Behind(g)) = statuses.get(name) {
                    prop_assert!(
                        *g as u64 == p.generation,
                        "fresh-status: {} shows check run {} after run {} reported",
                        name,
                        g,
                        p.generation
                    );
                }
            }
        }
    }

    #[tear_pbt::test]
    fn app_task_results_model() {
        std::env::set_var("GITHUB_TOKEN", "test"); // skip `gh auth token`
        property(gen::vec(act_gen(), 0..=30), |cx, acts| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let mut app = App::new(PathBuf::from("/nonexistent/flake"));
                app.cancel_token.cancel(); // every spawned task returns at once
                let mut p = Pending {
                    loads: 1,
                    ..Default::default()
                };
                for act in acts {
                    if matches!(app.state, AppState::Quitting) {
                        break;
                    }
                    step(cx, &mut app, &mut p, act).await;
                    check(&app, &p);
                }
            });
        })
        // Minimal failures found while hunting; each was a real bug.
        .example(vec![
            Act::DeliverLoad(true),
            Act::Key('c'),
            Act::DeliverCheck(0),
            Act::DeliverChangelog,
            Act::Key('q'),
            Act::DeliverCheck(0),
        ])
        .example(vec![
            Act::DeliverLoad(true),
            Act::Key('c'),
            Act::DeliverChangelog,
            Act::Key(' '),
            Act::Key('y'),
            Act::Key('y'),
        ])
        .example(vec![
            Act::DeliverLoad(true),
            Act::Key('r'),
            Act::DeliverLoad(true),
            Act::DeliverCheck(2),
            Act::DeliverCheck(0),
        ])
        .example(vec![
            Act::DeliverLoad(true),
            Act::Key('U'),
            Act::DeliverUpdate(true),
            Act::DeliverLoad(false),
        ])
        .runs(300)
        .check();
    }
}
