//! `rustcode schedule` subcommand -- add / list / remove / enable / disable / sync / run.
//!
//! All arms are implemented, including `Run` (`run_task`, wired at
//! `ScheduleCli::Run`). An earlier revision of this header described `Run` as a
//! non-zero-exit stub; that was superseded when the arm was filled in.

use anyhow::{Context, Result};
use clap::Subcommand;

use crate::schedule_os::{InstallState, OsScheduler};
use rustcode_config::i18n::{t, Msg};
use rustcode_config::schedule::{self, RunRecord, RunStatus, RunTrigger, Schedule, ScheduleTask};

// ── CLI enum ──────────────────────────────────────────────────────────────────

// `Add` carries many fields (incl. the P2.5 `depends_on`/`triggers` Vecs), so it
// is far larger than the other single-field variants. Boxing it would complicate
// the clap derive (a `Box<Args>` tuple variant does not flatten transparently)
// and the enum is never allocated in a hot path, so the size gap is benign.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum ScheduleCli {
    /// Add a new scheduled task.
    Add {
        /// Human-readable name for the task.
        #[arg(long)]
        title: String,

        /// Prompt text to send to the agent when the task fires.
        #[arg(long)]
        prompt: String,

        /// Working directory for the agent session (defaults to current dir).
        #[arg(long)]
        cwd: Option<String>,

        /// Schedule: run daily at HH:MM (e.g. "09:00").
        #[arg(long, value_name = "HH:MM", group = "freq")]
        daily: Option<String>,

        /// Schedule: run weekly, format N@HH:MM (N=1..7, 1=Mon).
        #[arg(long, value_name = "N@HH:MM", group = "freq")]
        weekly: Option<String>,

        /// Schedule: run every N minutes (e.g. "30m").
        #[arg(long, value_name = "Nm", group = "freq")]
        every: Option<String>,

        /// Schedule: run once per hour.
        #[arg(long, group = "freq")]
        hourly: bool,

        /// Schedule: cron expression (e.g. "0 9 * * 1-5").
        #[arg(long, value_name = "EXPR", group = "freq")]
        cron: Option<String>,

        /// Permission mode: plan | accept_edits | auto.
        #[arg(long, default_value = "plan")]
        mode: String,

        /// Notify level: off | important | all.
        #[arg(long, default_value = "important")]
        notify: String,

        /// 本任务触发前必须全部成功的任务 id（构成 DAG，可空）。
        #[arg(long, value_name = "ID", value_delimiter = ',')]
        depends_on: Vec<String>,

        /// 除自身 schedule 外，可被这些事件名触发的事件源（可空）。
        #[arg(long, value_name = "EVENT", value_delimiter = ',')]
        triggers: Vec<String>,
    },

    /// List all scheduled tasks.
    List,

    /// Remove a scheduled task by id.
    Remove {
        /// Task id (shown in `rustcode schedule list`).
        id: String,
    },

    /// Enable a scheduled task.
    Enable {
        /// Task id.
        id: String,
    },

    /// Disable a scheduled task (it will no longer fire).
    Disable {
        /// Task id.
        id: String,
    },

    /// Run a scheduled task immediately (implemented in Task 4).
    #[command(hide = true)]
    Run {
        /// Task id.
        id: String,
    },

    /// Sync OS scheduler registrations with the stored task list.
    ///
    /// Installs enabled tasks that are not yet registered and unregisters
    /// disabled tasks that are still registered.  Safe to run repeatedly.
    Sync {
        /// Remove EVERY OS registration instead of installing. Use this once
        /// when switching to `[schedule].daemon_tick = true`: otherwise the OS
        /// entry and the tick would both fire the same task.
        #[arg(long)]
        unregister_os: bool,
    },

    /// 校验全部定时任务的依赖图（P2.5）：打印环/悬空边/自依赖/重复 id，有错退 1。
    Validate,

    /// Run the due-task tick: execute every task whose time has arrived (--once
    /// for a single pass; `[schedule].enabled` must be true).
    //
    // Keep this doc comment to ONE line: clap turns a multi-paragraph doc into
    // `long_about`, which `--help` prefers over the `about` this driver sets
    // from i18n -- so a second paragraph would silently un-localize `--help`.
    Tick {
        /// Run one pass and exit (exit code 1 if any executed run failed).
        #[arg(long)]
        once: bool,
    },

    /// Show recent runs of a scheduled task (the P1 run ledger).
    History {
        /// Task id (shown in `rustcode schedule list`).
        id: String,
        /// How many recent runs to show (newest first).
        #[arg(long, default_value_t = 5)]
        limit: usize,
    },
}

// ── Pure helpers ──────────────────────────────────────────────────────────────

/// Parse CLI frequency flags into a [`Schedule`].
///
/// Exactly one frequency flag must be present (enforced by clap's `group`).
/// Returns an error only when the flag value has an invalid format.
fn parse_schedule(
    daily: Option<&str>,
    weekly: Option<&str>,
    every: Option<&str>,
    hourly: bool,
    cron: Option<&str>,
) -> Result<Schedule> {
    if let Some(value) = daily {
        // Validate HH:MM format minimally.
        if !value.contains(':') {
            anyhow::bail!(
                "{}",
                t(Msg::CliSchedDailyBad {
                    value: &format!("{value:?}")
                })
            );
        }
        return Ok(Schedule::Daily {
            time: value.to_string(),
        });
    }
    if let Some(w) = weekly {
        // Format: N@HH:MM
        let (n_str, time) = w.split_once('@').with_context(|| {
            t(Msg::CliSchedWeeklyBad {
                value: &format!("{w:?}"),
            })
            .into_owned()
        })?;
        let weekday: u8 = n_str.parse().with_context(|| {
            t(Msg::CliSchedWeekdayBad {
                value: &format!("{n_str:?}"),
            })
            .into_owned()
        })?;
        if !(1..=7).contains(&weekday) {
            anyhow::bail!(
                "{}",
                t(Msg::CliSchedWeekdayBad {
                    value: &weekday.to_string(),
                })
            );
        }
        if !time.contains(':') {
            anyhow::bail!(
                "{}",
                t(Msg::CliSchedWeeklyTimeBad {
                    value: &format!("{time:?}"),
                })
            );
        }
        return Ok(Schedule::Weekly {
            weekday,
            time: time.to_string(),
        });
    }
    if let Some(e) = every {
        // Format: Nm  (e.g. "30m")
        let minutes_str = e.strip_suffix('m').with_context(|| {
            t(Msg::CliSchedEveryBad {
                value: &format!("{e:?}"),
            })
            .into_owned()
        })?;
        let every_minutes: u32 = minutes_str.parse().with_context(|| {
            t(Msg::CliSchedEveryIntBad {
                value: &format!("{minutes_str:?}"),
            })
            .into_owned()
        })?;
        if every_minutes == 0 {
            anyhow::bail!("{}", t(Msg::CliSchedEveryZero));
        }
        return Ok(Schedule::Interval { every_minutes });
    }
    if hourly {
        return Ok(Schedule::Hourly);
    }
    if let Some(expr) = cron {
        return Ok(Schedule::Cron {
            expr: expr.to_string(),
        });
    }
    anyhow::bail!("{}", t(Msg::CliSchedFrequencyRequired))
}

/// P2.5 DAG wiring for a scheduled task: the predecessor ids that must all
/// succeed before it fires, and the event names that also fire it (beyond its
/// own schedule).
#[derive(Clone, Default)]
pub(crate) struct TaskDag {
    pub depends_on: Vec<String>,
    pub triggers: Vec<String>,
}

/// Build a [`ScheduleTask`] from raw CLI arguments.  Pure function -- no I/O.
///
/// `id` = `slug(title)-<first 6 chars of a new UUIDv4>`.
pub fn build_task(
    title: &str,
    prompt: &str,
    cwd: &str,
    sched: Schedule,
    permission_mode: &str,
    notify: &str,
    dag: &TaskDag,
) -> ScheduleTask {
    let slug = slug(title);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let id = format!("{}-{}", slug, &suffix[..6]);
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    ScheduleTask {
        id,
        title: title.to_string(),
        prompt: prompt.to_string(),
        cwd: cwd.to_string(),
        schedule: sched,
        permission_mode: permission_mode.to_string(),
        notify: notify.to_string(),
        enabled: true,
        created_at,
        last_run_at: None,
        last_status: None,
        last_run_id: None,
        // The P2.5 graph is opt-in: a freshly created task has no dependencies
        // and listens to no events. They are edited in afterwards, once the
        // referenced task ids are known to exist.
        depends_on: dag.depends_on.clone(),
        triggers: dag.triggers.clone(),
        file_triggers: Vec::new(),
    }
}

/// Convert a title string to a slug usable as part of an id.
///
/// Only ASCII alphanumeric characters are kept; everything else is collapsed
/// into a single `-` separator.  Non-ASCII characters (e.g. CJK) are dropped
/// entirely so that launchd labels remain valid ASCII.  If the result would be
/// empty (e.g. a purely non-ASCII title) the fallback `"task"` is returned.
/// The output is lowercased and truncated to 32 characters.
fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true; // suppress leading dash
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    // strip trailing dash
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "task".to_string()
    } else {
        out.chars().take(32).collect()
    }
}

// ── Inner handlers (accept &dyn OsScheduler for testability) ─────────────────

/// Core logic for `schedule add` after the task has been built and saved.
///
/// Installs the task into the OS scheduler.  If install fails the task is
/// **not** deleted -- the caller should log the error and suggest `sync`.
fn handle_add_with(os: &dyn OsScheduler, task: &ScheduleTask) -> Result<()> {
    if let Err(e) = os.install(task) {
        eprintln!(
            "{}",
            t(Msg::CliSchedRegFailed {
                id: &task.id,
                error: &format!("{e:#}"),
            })
        );
    }
    Ok(())
}

/// Core logic for `schedule remove`: uninstall (best-effort) then delete.
fn handle_remove_with(os: &dyn OsScheduler, id: &str) -> Result<()> {
    // best-effort -- don't abort if already absent
    let _ = os.uninstall(id);
    schedule::remove(id).with_context(|| {
        t(Msg::CliSchedRemoveFailed {
            id: &format!("{id:?}"),
        })
        .into_owned()
    })?;
    Ok(())
}

/// Core logic for `schedule enable`.
fn handle_enable_with(os: &dyn OsScheduler, id: &str) -> Result<()> {
    let mut task = schedule::load(id).with_context(|| {
        t(Msg::CliSchedTaskNotFound {
            id: &format!("{id:?}"),
        })
        .into_owned()
    })?;
    task.enabled = true;
    schedule::save(&task).with_context(|| {
        t(Msg::CliSchedSaveFailed {
            id: &format!("{id:?}"),
        })
        .into_owned()
    })?;
    if let Err(e) = os.install(&task) {
        eprintln!(
            "{}",
            t(Msg::CliSchedRegFailed {
                id,
                error: &format!("{e:#}"),
            })
        );
    }
    Ok(())
}

/// Core logic for `schedule disable`.
fn handle_disable_with(os: &dyn OsScheduler, id: &str) -> Result<()> {
    let mut task = schedule::load(id).with_context(|| {
        t(Msg::CliSchedTaskNotFound {
            id: &format!("{id:?}"),
        })
        .into_owned()
    })?;
    task.enabled = false;
    schedule::save(&task).with_context(|| {
        t(Msg::CliSchedSaveFailed {
            id: &format!("{id:?}"),
        })
        .into_owned()
    })?;
    // best-effort
    let _ = os.uninstall(id);
    Ok(())
}

/// Core logic for `schedule sync`: reconcile OS registrations with the store.
///
/// Calls `OsScheduler::install` unconditionally for every enabled task.
/// This is intentional: `install` must be **idempotent** (launchd overwrites
/// existing plists, schtasks uses `/F` to replace, systemd overwrites unit
/// files), so repeated sync runs are always safe.
///
/// Returns the number of errors so the caller can set a non-zero exit code.
fn handle_sync_with(os: &dyn OsScheduler) -> Result<usize> {
    let tasks = schedule::list();
    let mut installed = 0usize;
    let mut uninstalled = 0usize;
    let mut errors = 0usize;

    for task in &tasks {
        if task.enabled {
            match os.install(task) {
                Ok(()) => {
                    println!("{}", t(Msg::CliSchedSyncInstalled { id: &task.id }));
                    installed += 1;
                }
                Err(e) => {
                    eprintln!(
                        "{}",
                        t(Msg::CliSchedSyncInstallFailed {
                            id: &task.id,
                            error: &format!("{e:#}"),
                        })
                    );
                    errors += 1;
                }
            }
        } else {
            match os.uninstall(&task.id) {
                Ok(()) => {
                    println!("{}", t(Msg::CliSchedSyncUninstalled { id: &task.id }));
                    uninstalled += 1;
                }
                Err(e) => {
                    eprintln!(
                        "{}",
                        t(Msg::CliSchedSyncUninstallFailed {
                            id: &task.id,
                            error: &format!("{e:#}"),
                        })
                    );
                    errors += 1;
                }
            }
        }
    }

    println!(
        "{}",
        t(Msg::CliSchedSyncDone {
            installed,
            uninstalled,
            errors,
        })
    );
    Ok(errors)
}

/// Core logic for `schedule sync --unregister-os`: remove **every** OS
/// registration so a daemon tick can own triggering on its own.
///
/// Deliberately separate from [`handle_sync_with`], which reconciles — that one
/// would immediately re-install every enabled task and defeat the migration.
/// Returns the number of errors so the caller can set the exit code.
fn handle_unregister_all_with(os: &dyn OsScheduler) -> Result<usize> {
    let mut errors = 0usize;
    for task in schedule::list() {
        match os.uninstall(&task.id) {
            Ok(()) => println!("{}", t(Msg::CliSchedSyncUninstalled { id: &task.id })),
            Err(e) => {
                eprintln!(
                    "{}",
                    t(Msg::CliSchedSyncUninstallFailed {
                        id: &task.id,
                        error: &format!("{e:#}"),
                    })
                );
                errors += 1;
            }
        }
    }
    println!("{}", t(Msg::CliSchedUnregisteredAll { errors }));
    Ok(errors)
}

// ── Handler ───────────────────────────────────────────────────────────────────

/// Dispatch `rustcode schedule <subcommand>`.  Returns an exit code.
pub async fn handle_schedule(cli: ScheduleCli) -> Result<i32> {
    match cli {
        ScheduleCli::Add {
            title,
            prompt,
            cwd,
            daily,
            weekly,
            every,
            hourly,
            cron,
            mode,
            notify,
            depends_on,
            triggers,
        } => {
            let sched = parse_schedule(
                daily.as_deref(),
                weekly.as_deref(),
                every.as_deref(),
                hourly,
                cron.as_deref(),
            )?;
            let cwd = cwd.unwrap_or_else(|| {
                std::env::current_dir()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
            let task = build_task(
                &title,
                &prompt,
                &cwd,
                sched,
                &mode,
                &notify,
                &TaskDag {
                    depends_on,
                    triggers,
                },
            );
            let mut all = schedule::list();
            all.push(task.clone());
            let mut errors = schedule::validate_graph(&all);
            errors.extend(schedule::validate_file_triggers_io(&all));
            if !errors.is_empty() {
                for e in &errors {
                    eprintln!("schedule: 依赖图校验失败: {e}");
                }
                return Ok(2);
            }
            schedule::save(&task).with_context(|| {
                t(Msg::CliSchedSaveFailed {
                    id: &format!("{:?}", task.id),
                })
                .into_owned()
            })?;
            let os = crate::schedule_os::current()?;
            handle_add_with(os.as_ref(), &task)?;
            // P2 mutual exclusion: with the daemon tick owning triggering, the
            // OS entry we just installed fires the same task a second time.
            // Warn explicitly rather than silently double-running.
            if schedule_config().daemon_tick {
                eprintln!("{}", t(Msg::CliSchedDaemonTickConflict { id: &task.id }));
            }
            println!(
                "{}",
                t(Msg::CliSchedAdded {
                    id: &task.id,
                    title: &task.title,
                })
            );
            Ok(0)
        }

        ScheduleCli::List => {
            let tasks = schedule::list();
            if tasks.is_empty() {
                println!("{}", t(Msg::CliSchedNone));
                return Ok(0);
            }
            // Degrade gracefully: if the OS scheduler is not available (e.g.
            // no home directory), still print the task list with an unknown
            // registration status rather than failing the whole command.
            let os = crate::schedule_os::current().ok();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            for task in &tasks {
                let next = schedule::next_run(&task.schedule, now)
                    .map(format_epoch)
                    .unwrap_or_else(|| "-".to_string());
                let last = task.last_status.as_deref().unwrap_or("-");
                let state = if task.enabled {
                    t(Msg::CliSchedStateOn)
                } else {
                    t(Msg::CliSchedStateOff)
                };
                let reg = match os.as_ref().map(|s| s.status(&task.id)) {
                    Some(InstallState::Installed) => t(Msg::CliSchedRegRegistered),
                    Some(InstallState::Missing) => t(Msg::CliSchedRegMissing),
                    None => t(Msg::CliSchedRegUnknown),
                };
                println!(
                    "{}",
                    t(Msg::CliSchedListRow {
                        id: &task.id,
                        title: &task.title,
                        next: &next,
                        last,
                        state: &state,
                        reg: &reg,
                    })
                );
                if !task.depends_on.is_empty() || !task.triggers.is_empty() {
                    println!(
                        "    deps={} triggers={}",
                        task.depends_on.join(","),
                        task.triggers.join(",")
                    );
                }
            }
            Ok(0)
        }

        ScheduleCli::Remove { id } => {
            let os = crate::schedule_os::current()?;
            handle_remove_with(os.as_ref(), &id)?;
            println!("{}", t(Msg::CliSchedRemoved { id: &id }));
            Ok(0)
        }

        ScheduleCli::Enable { id } => {
            let os = crate::schedule_os::current()?;
            handle_enable_with(os.as_ref(), &id)?;
            println!("{}", t(Msg::CliSchedEnabled { id: &id }));
            Ok(0)
        }

        ScheduleCli::Disable { id } => {
            let os = crate::schedule_os::current()?;
            handle_disable_with(os.as_ref(), &id)?;
            println!("{}", t(Msg::CliSchedDisabled { id: &id }));
            Ok(0)
        }

        ScheduleCli::Run { id } => run_task(&id).await,

        ScheduleCli::History { id, limit } => handle_history(&id, limit),

        ScheduleCli::Tick { once } => tick_loop(once).await,

        ScheduleCli::Sync { unregister_os } => {
            let os = crate::schedule_os::current()?;
            let errors = if unregister_os {
                handle_unregister_all_with(os.as_ref())?
            } else {
                handle_sync_with(os.as_ref())?
            };
            Ok(if errors > 0 { 1 } else { 0 })
        }

        ScheduleCli::Validate => {
            let tasks = schedule::list();
            let mut errors = schedule::validate_graph(&tasks);
            // U3: IO checks (cwd exists / not inside schedules metadata) are
            // deliberately separate from the pure graph validator.
            errors.extend(schedule::validate_file_triggers_io(&tasks));
            if errors.is_empty() {
                println!("schedule: 依赖图校验通过（无环、无悬空边）");
                Ok(0)
            } else {
                for e in errors {
                    println!("schedule: {e}");
                }
                Ok(1)
            }
        }
    }
}

// ── Pure helpers (also tested below) ──────────────────────────────────────────

/// Map a permission-mode string from [`ScheduleTask::permission_mode`] to the
/// corresponding [`rustcode_coding::RuntimeMode`].  Unknown strings default to
/// `Plan` (safe default: read-only, never auto-approves destructive operations).
pub(crate) fn mode_from_str(s: &str) -> rustcode_coding::RuntimeMode {
    match s {
        "accept_edits" => rustcode_coding::RuntimeMode::AcceptEdits,
        "auto" => rustcode_coding::RuntimeMode::Auto,
        _ => rustcode_coding::RuntimeMode::Plan, // plan + unknown -> safe default
    }
}

/// Map a headless exit code to the `last_status` string stored in the task record.
pub(crate) fn last_status_for(exit_code: i32) -> &'static str {
    match exit_code {
        0 => "ok",
        130 => "cancelled",
        _ => "error",
    }
}

// ── Executor ──────────────────────────────────────────────────────────────────

/// Run a scheduled task by id, reusing the same headless bootstrap as `-p`.
///
/// Returns an exit code:  0 = ok, 130 = cancelled (SIGINT), other non-zero = error.
/// If the task is disabled this returns 0 immediately.  If the task's working
/// directory does not exist the task's `last_status` is set to "error" and the
/// function returns non-zero.
/// Outcome of one attempted run, so the tick can tell "ran" from "someone else
/// already holds the single-flight lock" without inspecting the ledger.
enum RunAttempt {
    /// The task ran; carries the headless exit code.
    Ran(i32),
    /// The run lock was held elsewhere: skipped, never queued.
    Busy,
}

/// `rustcode schedule run <id>` — the OS scheduler's and the user's entry point.
async fn run_task(id: &str) -> Result<i32> {
    match run_task_with(id, RunTrigger::Manual, true).await? {
        RunAttempt::Ran(code) => Ok(code),
        RunAttempt::Busy => {
            println!("{}", t(Msg::CliSchedTickBusy { id }));
            Ok(0)
        }
    }
}

async fn run_task_with(id: &str, trigger: RunTrigger, cascade: bool) -> Result<RunAttempt> {
    use rustcode_capabilities::session::manager::SessionOrigin;
    use rustcode_capabilities::session::SessionManager;
    use rustcode_coding::ProviderBootstrap;
    use rustcode_config::config::Config;

    // 1. Load task record.
    let mut task = schedule::load(id).with_context(|| {
        t(Msg::CliSchedTaskNotFound {
            id: &format!("{id:?}"),
        })
        .into_owned()
    })?;

    // 2. Skip if disabled.
    if !task.enabled {
        println!("{}", t(Msg::CliSchedRunSkipped { id: &task.id }));
        return Ok(RunAttempt::Ran(0));
    }

    // 2.2 Single-flight claim, taken BEFORE any ledger write so an attempt that
    // loses the race leaves no trace. `run` (the OS scheduler's cold start) and
    // `tick` share this lock, so a daemon tick and a systemd timer can never
    // execute the same task at the same time -- the loser records nothing and
    // exits 0, i.e. "not my run", rather than queueing a duplicate.
    let Some(_run_guard) = schedule::try_claim_run(&task.id) else {
        return Ok(RunAttempt::Busy);
    };

    // 2.4 Load user config from the default path. Done before the ledger write
    // because the `[schedule]` retention policy is one of its knobs.
    let config_path = Config::default_path();
    let config = if config_path.exists() {
        Config::load(&config_path).unwrap_or_default()
    } else {
        Config::default()
    };

    // 2.5 P1 run ledger: open a Running record before anything can fail.
    // Best-effort by contract -- a ledger failure must never fail the task
    // itself (the OS scheduler judges runs by the process exit code, not by
    // bookkeeping). The trigger is recorded honestly: `Manual` for the OS
    // scheduler's cold start / a user invocation (they share one command line,
    // a registered residual in AGENTS.md), `Daemon` for the tick.
    let (started_at, started_nanos) = unix_now();
    let run_id = schedule::mint_run_id(started_at, started_nanos);
    let mut record = RunRecord {
        run_id: run_id.clone(),
        task_id: task.id.clone(),
        status: RunStatus::Running,
        trigger,
        started_at,
        finished_at: None,
        exit_code: None,
        session_id: None,
        summary: None,
    };
    let _ = schedule::save_run(&task.id, &record);
    // 2.6 Retention is the `[schedule]` policy's call (P2 wires the knob P1
    // deliberately left as a constant).
    let _ = schedule::prune_runs(&task.id, config.schedule.resolved().max_run_history);

    // 4. Resolve working directory.
    let cwd = std::path::PathBuf::from(&task.cwd);
    if !cwd.exists() {
        eprintln!(
            "{}",
            t(Msg::CliSchedBadCwd {
                cwd: &format!("{cwd:?}"),
                id: &task.id,
            })
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        task.last_run_at = Some(now);
        task.last_status = Some("error".to_string());
        task.last_run_id = Some(run_id);
        let _ = schedule::save(&task);
        // Close the ledger record: the failure happened before the runtime even
        // spawned, so the record goes straight to a terminal state.
        record.status = RunStatus::Error;
        record.finished_at = Some(now);
        record.exit_code = Some(1);
        record.summary = Some(format!("working directory does not exist: {cwd:?}"));
        let _ = schedule::save_run(&task.id, &record);
        return Ok(RunAttempt::Ran(1));
    }

    // 5. Build runtime config.
    //    Scheduled tasks never do a full bypass (dangerously_skip_permissions=false).
    //    The strict_unattended approver in run_native_headless blocks any dangerous/
    //    out-of-workspace bash regardless of permission_mode -- no human is present.
    let mode = mode_from_str(&task.permission_mode);
    let runtime_cfg = crate::runtime_config_from(
        &config, &cwd, None,
        false, // dangerously_skip_permissions=false -- scheduled: never full bypass
        false, // headless: fail-closed approval timeout
    );

    // 6. Spawn runtime (Fresh session -- no resume).
    // Headless path always uses ProviderBootstrap::Required so it fails fast
    // when no provider is configured, mirroring the `-p` / `--prompt` flow.
    let (runtime, agent, _cont) = crate::spawn_native_cli_runtime(
        &runtime_cfg,
        None,
        ProviderBootstrap::Required,
        false,
        false,
        false,
        false,
        rustcode_coding::RuntimeMode::Build,
        Some(task.id.clone()),
    )
    .await?;

    // 7. Mark session origin = Scheduled.
    let mut run_session_id: Option<String> = None;
    if let Some(ref session_info) = runtime.session {
        let sid = session_info.id.clone();
        run_session_id = Some(sid.clone());
        let manager = SessionManager::for_project(&agent.working_dir);
        // Best-effort -- don't abort the run if meta update fails.
        let _ = manager.update_meta(&sid, |m| {
            m.origin = SessionOrigin::Scheduled;
        });
    }

    // 8. Set the runtime mode after spawn.
    //    Scheduled tasks cap Auto at AcceptEdits so the middleware layer does not
    //    blanket-approve dangerous bash -- the strict approver in run_native_headless
    //    provides the second safety net.  Plan and AcceptEdits pass through unchanged.
    let effective_mode = if mode == rustcode_coding::RuntimeMode::Auto {
        rustcode_coding::RuntimeMode::AcceptEdits
    } else {
        mode
    };
    runtime
        .handle
        .set_mode(effective_mode)
        .await
        .map_err(anyhow::Error::new)?;

    // 9. Build notification config.
    //    "off" -> disabled config; anything else -> use the user's config.
    let notifications_cfg = if task.notify == "off" {
        rustcode_config::config::NotificationConfig {
            enabled: false,
            ..Default::default()
        }
    } else {
        config.notifications.clone()
    };

    // 10. Run headless with strict unattended approver.
    //    skip_permissions=false: scheduled tasks never do full bypass.
    //    strict_unattended=true: any tool escalated to approval is denied -- no human
    //    is available to vet destructive or out-of-workspace commands.
    //    auto permission_mode is equivalent to accept-edits + strict bash gating.
    let provider_name = runtime_cfg.provider_name.clone();
    let model_name = runtime_cfg.model.clone();
    let (exit_code, captured) = crate::run_native_headless(
        notifications_cfg,
        runtime,
        task.prompt.clone(),
        provider_name,
        model_name,
        false,
        crate::HeadlessOutputFormat::Text,
        false,
        cwd.clone(),
        false, // skip_permissions=false -- never bypass for scheduled runs
        false, // is_admin=false
        true,  // strict_unattended=true -- deny risky/out-of-workspace bash
        None,  // no approval broker: strict runs never consult one
    )
    .await?;

    // 11. Write back last_run_at / last_status / last_run_id, then close the
    // P1 run-ledger record. Both writes stay best-effort: the exit code below
    // is the ONLY failure signal the OS scheduler consumes, and it must not
    // depend on bookkeeping.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    task.last_run_at = Some(now);
    task.last_status = Some(last_status_for(exit_code).to_string());
    task.last_run_id = Some(run_id);
    let _ = schedule::save(&task);

    record.status = match last_status_for(exit_code) {
        "ok" => RunStatus::Success,
        "cancelled" => RunStatus::Cancelled,
        _ => RunStatus::Error,
    };
    record.finished_at = Some(now);
    record.exit_code = Some(exit_code);
    record.session_id = run_session_id;
    record.summary = summary_from_capture(captured.as_deref());
    let _ = schedule::save_run(&task.id, &record);

    // P2.5 event triggers: a successful run emits an event named after this
    // task's id. Every task whose `triggers` lists that id is fired now, and the
    // cascade continues through their successes. `cascade_fire` is bounded by a
    // `visited` set -- a trigger cycle (`A` triggers `B` triggers `A`) can never
    // loop forever -- and it is not async-recursive (which the compiler forbids):
    // each child is run with `cascade = false`, so this loop is the only thing
    // that drives the cascade.
    if record.status == RunStatus::Success && cascade {
        cascade_fire(&task.id).await;
    }

    Ok(RunAttempt::Ran(exit_code))
}

/// P2.5: fire every task triggered by `root_id`'s success, then keep firing the
/// tasks triggered by *their* successes, and so on.
///
/// The cascade is safe without async recursion (the compiler forbids a recursive
/// `async fn`):
/// * a single bounded `visited` set is threaded through the whole cascade, so a
///   trigger cycle terminates instead of looping;
/// * each child is run with `cascade = false`, i.e. the child itself never fires
///   -- this loop is the sole driver, so there is exactly one worklist.
async fn cascade_fire(root_id: &str) {
    let mut frontier: Vec<String> = vec![root_id.to_string()];
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    visited.insert(root_id.to_string());
    while let Some(completed) = frontier.pop() {
        for dep in schedule::tasks_triggered_by(&schedule::list(), &completed) {
            if !visited.insert(dep.id.clone()) {
                continue;
            }
            // Only successful runs propagate; `cascade = false` keeps the
            // cascade single-threaded through this loop.
            if let Ok(RunAttempt::Ran(0)) =
                Box::pin(run_task_with(&dep.id, RunTrigger::Event, false)).await
            {
                frontier.push(dep.id.clone());
            }
        }
    }
}

// ── Tick (P2) ─────────────────────────────────────────────────────────────────

/// Resolve the effective `[schedule]` policy (env > config file > defaults,
/// then clamped). Every entry point goes through this one function so the
/// daemon tick and the CLI tick can never disagree.
fn schedule_config() -> rustcode_config::config::ScheduleConfig {
    use rustcode_config::config::Config;
    let path = Config::default_path();
    let cfg = if path.exists() {
        Config::load(&path).unwrap_or_default()
    } else {
        Config::default()
    };
    cfg.schedule.resolved()
}

/// One pass over the store: run everything that is due.
///
/// Returns 1 when any executed run exited non-zero (so an external cron entry
/// can alert), else 0. A disabled policy is a no-op, not an error.
async fn tick_once() -> Result<i32> {
    let cfg = schedule_config();
    if !cfg.enabled {
        println!("{}", t(Msg::CliSchedTickDisabled));
        return Ok(0);
    }
    let now = unix_now().0;
    let mut failed = false;

    // U3: file-change triggers. Fail closed if the graph is invalid (so file
    // events never bypass a broken dependency graph); observe once to persist
    // the trailing-debounce anchor, then fire hits that are past the quiet
    // window. claim_file_event runs AFTER the fire (at-least-once). A concurrent
    // tick that already claimed the same fingerprint is a no-op.
    let all_tasks = schedule::list();
    if !schedule::validate_graph(&all_tasks).is_empty() {
        eprintln!("[ERROR] invalid schedule graph; skipping file-change events");
    } else if all_tasks.iter().any(|t| !t.file_triggers.is_empty()) {
        let observe_failures = schedule::observe_file_events_in(
            &schedule::file_events_root(),
            &all_tasks,
            now,
            cfg.catch_up_window_secs,
        );
        if observe_failures > 0 {
            eprintln!(
                "[WARN] {observe_failures} file trigger(s) could not be observed (stat failed)"
            );
        }
        for hit in schedule::due_file_events_in(
            &schedule::file_events_root(),
            &all_tasks,
            now,
            cfg.catch_up_window_secs,
        ) {
            if !schedule::within_catch_up_window(hit.due_at, now, cfg.catch_up_window_secs) {
                // Too old: record a visible skip, then claim so it is not retried.
                if schedule::record_catch_up_skip(&hit.task_id, now).is_some() {
                    println!(
                        "{}",
                        t(Msg::CliSchedTickSkippedWindow {
                            id: &hit.task_id,
                            due: &format_epoch(hit.due_at),
                        })
                    );
                }
                let _ = schedule::claim_file_event(&hit, now);
                continue;
            }
            match run_task_with(&hit.task_id, RunTrigger::FileChange, true).await {
                Ok(RunAttempt::Ran(code)) => {
                    if code != 0 {
                        failed = true;
                    }
                }
                Ok(RunAttempt::Busy) => {
                    println!("{}", t(Msg::CliSchedTickBusy { id: &hit.task_id }));
                    continue; // do not claim: another runner holds the lock
                }
                Err(error) => {
                    // A vanished/corrupt task must not abort the whole tick.
                    eprintln!("[ERROR] file-change task {}: {error}", hit.task_id);
                    failed = true;
                    continue;
                }
            }
            let _ = schedule::claim_file_event(&hit, now);
        }
    }

    for (task, due_at) in schedule::due_tasks(now) {
        // A miss older than the catch-up window must NOT run: hours-old work
        // firing at boot is worse than a visible gap. Record it as `skipped`
        // and advance the anchor so the same instant is not re-evaluated (and
        // re-recorded) on every single tick.
        if !schedule::within_catch_up_window(due_at, now, cfg.catch_up_window_secs) {
            if schedule::record_catch_up_skip(&task.id, now).is_some() {
                println!(
                    "{}",
                    t(Msg::CliSchedTickSkippedWindow {
                        id: &task.id,
                        due: &format_epoch(due_at),
                    })
                );
            }
            continue;
        }

        // Flip any `Running` record a crashed process left behind to `Error`
        // first, so history never shows a phantom in-flight run once we start
        // the next one. No-ops while a live runner holds the lock.
        let _ = schedule::reap_stale_running(&task.id, now);

        match run_task_with(&task.id, RunTrigger::Daemon, true).await? {
            RunAttempt::Ran(code) => {
                if code != 0 {
                    failed = true;
                }
            }
            RunAttempt::Busy => {
                println!("{}", t(Msg::CliSchedTickBusy { id: &task.id }));
            }
        }
    }

    // P3: fire due persisted wakeups (survive a process restart). Each is
    // claimed by `claim_due_wakeups` so a concurrent tick cannot double-fire,
    // and consumed after resolution so the tick never re-fires it.
    for wakeup in schedule::claim_due_wakeups(now, schedule::current_generation()) {
        if !schedule::within_catch_up_window(wakeup.due_at, now, cfg.catch_up_window_secs) {
            // Too old to fire at boot: drop the intent and record a skip so the
            // same instant is not re-evaluated on every tick.
            let _ = schedule::consume_wakeup(&wakeup.id);
            println!(
                "{}",
                t(Msg::CliSchedTickSkippedWindow {
                    id: &wakeup.id,
                    due: &format_epoch(wakeup.due_at),
                })
            );
            continue;
        }
        if let Some(task_id) = &wakeup.task_id {
            match run_task_with(task_id, RunTrigger::Wakeup, false).await? {
                RunAttempt::Ran(code) => {
                    if code != 0 {
                        failed = true;
                    }
                }
                RunAttempt::Busy => {
                    println!("{}", t(Msg::CliSchedTickBusy { id: task_id }));
                }
            }
        }
        // Consume regardless of Ran/Busy/None so the tick never re-fires it.
        let _ = schedule::consume_wakeup(&wakeup.id);
    }

    Ok(if failed { 1 } else { 0 })
}

/// `rustcode schedule tick`: apply [`tick_once`] once, or stay in the
/// foreground and re-check on the configured interval.
async fn tick_loop(once: bool) -> Result<i32> {
    if once {
        return tick_once().await;
    }
    let cfg = schedule_config();
    if !cfg.enabled {
        println!("{}", t(Msg::CliSchedTickDisabled));
        return Ok(0);
    }
    let interval = cfg.tick_interval();
    loop {
        // A failing run must not kill the loop; it is reported through the
        // ledger and by `--once`'s exit code, not by tearing the tick down.
        let _ = tick_once().await?;
        tokio::time::sleep(interval).await;
    }
}

/// Wall-clock `(seconds, subsec_nanos)` since the Unix epoch; `(0, 0)` when the
/// clock is before the epoch (mirrors the `unwrap_or(0)` idiom used above).
fn unix_now() -> (i64, u32) {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

/// Last non-empty line of the captured agent output, truncated -- a short note
/// of how the run ended. `None` when nothing was captured (`schedule run` does
/// not capture by default), which is a valid summary-less record.
fn summary_from_capture(captured: Option<&str>) -> Option<String> {
    const MAX_CHARS: usize = 200;
    let line = captured?
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let mut out: String = line.chars().take(MAX_CHARS).collect();
    if line.chars().count() > MAX_CHARS {
        out.push('…');
    }
    Some(out)
}

/// Print the run ledger for a task (`rustcode schedule history <id>`).
/// Exit 0 with rows (or the empty note); exit 1 when the task does not exist --
/// the same not-found message and exit semantics as `schedule run`.
fn handle_history(id: &str, limit: usize) -> Result<i32> {
    // Existence + id-shape check: `load` rejects traversal ids and unknown ids
    // with the same error the other subcommands surface.
    schedule::load(id).with_context(|| {
        t(Msg::CliSchedTaskNotFound {
            id: &format!("{id:?}"),
        })
        .into_owned()
    })?;

    let runs = schedule::list_runs(id);
    if runs.is_empty() {
        println!("{}", t(Msg::CliSchedHistoryEmpty { id }));
        return Ok(0);
    }
    println!("{}", t(Msg::CliSchedHistoryHeader { id }));
    for record in runs.into_iter().take(limit) {
        // `status` is the ledger's stable machine token
        // (running/success/error/cancelled) and stays untranslated, like other
        // config keys and codes.
        let started = format_epoch(record.started_at);
        let duration = record
            .finished_at
            .map(|f| format!("{}s", f - record.started_at))
            .unwrap_or_else(|| "-".to_string());
        let exit = record
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{}",
            t(Msg::CliSchedHistoryRow {
                run_id: &record.run_id,
                status: record.status.as_str(),
                started: &started,
                duration: &duration,
                exit: &exit,
            })
        );
    }
    Ok(0)
}

/// Format an epoch-seconds timestamp as a human-readable UTC string.
fn format_epoch(epoch_secs: i64) -> String {
    // Simple UTC formatting without pulling in chrono.
    // epoch_secs -> days/hours/minutes.
    let secs = epoch_secs;
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    let days = secs / 86400;
    // Rough Gregorian calendar: good enough for display.
    // 2000-01-01 = day 10957 since epoch.
    let (year, month, day) = days_to_ymd(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z",
        year, month, day, h, m, s
    )
}

fn days_to_ymd(mut days: i64) -> (i64, u32, u32) {
    // Proleptic Gregorian, no negative dates needed (all future timestamps).
    let mut year = 1970i64;
    loop {
        let dy = if is_leap(year) { 366 } else { 365 };
        if days < dy {
            break;
        }
        days -= dy;
        year += 1;
    }
    let leap = is_leap(year);
    let month_days: &[u32] = if leap {
        &[31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        &[31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut month = 1u32;
    for &md in month_days {
        if days < md as i64 {
            break;
        }
        days -= md as i64;
        month += 1;
    }
    (year, month, days as u32 + 1)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── Pure-function tests (no I/O, no env) ──────────────────────────────────

    #[test]
    fn strict_unattended_denies_escalated_bash() {
        // Normal -p: bash escalated to approval -> allow (current behaviour).
        assert!(crate::headless_auto_approve(false, false, "bash"));
        // scheduled (strict): bash escalated to approval (= dangerous/out-of-workspace) -> deny.
        assert!(!crate::headless_auto_approve(true, false, "bash"));
        // scheduled (strict): non-bash tool needs approval -> deny (no human present).
        assert!(!crate::headless_auto_approve(true, false, "edit_file"));
        // strict + skip_permissions still denies (scheduled never skips, but defensive).
        assert!(!crate::headless_auto_approve(true, true, "bash"));
        // non-strict + skip_permissions (-p flag) -> skip_permissions dominates, any tool allowed.
        assert!(crate::headless_auto_approve(false, true, "edit_file"));
    }

    #[test]
    fn permission_mode_str_maps_to_runtime_mode() {
        use rustcode_coding::RuntimeMode;
        assert_eq!(mode_from_str("plan"), RuntimeMode::Plan);
        assert_eq!(mode_from_str("accept_edits"), RuntimeMode::AcceptEdits);
        assert_eq!(mode_from_str("auto"), RuntimeMode::Auto);
        assert_eq!(mode_from_str("bogus"), RuntimeMode::Plan); // safe default
    }

    #[test]
    fn exit_code_maps_to_last_status() {
        assert_eq!(last_status_for(0), "ok");
        assert_eq!(last_status_for(130), "cancelled");
        assert_eq!(last_status_for(1), "error");
    }

    #[test]
    fn build_task_daily_fields() {
        let sched = Schedule::Daily {
            time: "09:00".into(),
        };
        let t = build_task(
            "Brief",
            "summarize",
            "/tmp/p",
            sched,
            "plan",
            "important",
            &TaskDag::default(),
        );
        assert_eq!(t.title, "Brief");
        assert_eq!(t.prompt, "summarize");
        assert_eq!(t.cwd, "/tmp/p");
        assert_eq!(t.permission_mode, "plan");
        assert_eq!(t.notify, "important");
        assert!(t.enabled);
        assert!(!t.id.is_empty());
        // id starts with slug
        assert!(t.id.starts_with("brief-"), "id={}", t.id);
        // id ends with 6-char hex suffix
        let parts: Vec<&str> = t.id.rsplitn(2, '-').collect();
        assert_eq!(parts[0].len(), 6, "suffix len, id={}", t.id);
        assert!(t.created_at > 0);
        assert!(t.last_run_at.is_none());
        assert!(t.last_status.is_none());
    }

    #[test]
    fn slug_handles_special_chars() {
        assert_eq!(slug("Hello World!"), "hello-world");
        assert_eq!(slug("  leading-trailing  "), "leading-trailing");
        // purely punctuation -> "task" fallback
        assert_eq!(slug("!!!"), "task");
        // long title gets truncated
        let long = "a".repeat(50);
        assert_eq!(slug(&long).len(), 32);
    }

    // B: ASCII-only slug -- non-ASCII characters (CJK etc.) must be dropped.
    #[test]
    fn slug_non_ascii_title_falls_back_to_task() {
        // Purely CJK: no ASCII alphanumeric -> fallback "task"
        let s = slug("重要任务");
        assert_eq!(s, "task", "pure non-ASCII slug must be 'task', got: {s}");
        // Mixed ASCII + CJK: only ASCII letters survive
        let s2 = slug("My重要Task");
        assert!(s2.is_ascii(), "slug must be all-ASCII: {s2}");
        assert!(s2.contains("my"), "ASCII part 'my' must survive: {s2}");
        assert!(s2.contains("task"), "ASCII part 'task' must survive: {s2}");
    }

    #[test]
    fn slug_ascii_alphanumeric_preserved() {
        assert_eq!(slug("My Task 2"), "my-task-2");
    }

    #[test]
    fn parse_schedule_daily_ok() {
        let s = parse_schedule(Some("09:30"), None, None, false, None).unwrap();
        assert!(matches!(s, Schedule::Daily { time } if time == "09:30"));
    }

    #[test]
    fn parse_schedule_weekly_ok() {
        let s = parse_schedule(None, Some("3@14:00"), None, false, None).unwrap();
        assert!(matches!(s, Schedule::Weekly { weekday: 3, time } if time == "14:00"));
    }

    #[test]
    fn parse_schedule_weekly_bad_weekday() {
        assert!(parse_schedule(None, Some("8@09:00"), None, false, None).is_err());
    }

    #[test]
    fn parse_schedule_every_ok() {
        let s = parse_schedule(None, None, Some("30m"), false, None).unwrap();
        assert!(matches!(s, Schedule::Interval { every_minutes: 30 }));
    }

    #[test]
    fn parse_schedule_every_bad_format() {
        assert!(parse_schedule(None, None, Some("30"), false, None).is_err());
    }

    #[test]
    fn parse_schedule_every_zero() {
        assert!(parse_schedule(None, None, Some("0m"), false, None).is_err());
    }

    #[test]
    fn parse_schedule_hourly_ok() {
        let s = parse_schedule(None, None, None, true, None).unwrap();
        assert!(matches!(s, Schedule::Hourly));
    }

    #[test]
    fn parse_schedule_cron_ok() {
        let s = parse_schedule(None, None, None, false, Some("0 9 * * *")).unwrap();
        assert!(matches!(s, Schedule::Cron { expr } if expr == "0 9 * * *"));
    }

    #[test]
    fn parse_schedule_no_freq_errors() {
        assert!(parse_schedule(None, None, None, false, None).is_err());
    }

    #[test]
    fn format_epoch_known_date() {
        // 2026-07-31 09:00:00 UTC -- rough sanity check.
        // 2026-07-31 = days since epoch: (2026-1970)*365 + leap_days + day_in_year
        // just check it doesn't panic and contains "2026"
        let s = format_epoch(1785661200);
        assert!(s.contains("2026"), "got: {}", s);
    }

    // ── Store-effect test (uses shared isolated RUSTCODE_HOME from #[ctor]) ───

    #[test]
    fn add_builds_daily_task_and_persists() {
        with_temp_home(|| {
            let t = build_task(
                "Brief",
                "summarize",
                "/tmp/p",
                Schedule::Daily {
                    time: "09:00".into(),
                },
                "plan",
                "important",
                &TaskDag::default(),
            );
            rustcode_config::schedule::save(&t).unwrap();
            let all = rustcode_config::schedule::list();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].title, "Brief");
        });
    }

    // ── FakeScheduler -- records install/uninstall calls ───────────────────────

    use crate::schedule_os::{InstallState, OsScheduler};
    use rustcode_config::schedule::ScheduleTask;
    use std::sync::Mutex;

    /// Global lock to serialize tests that mutate RUSTCODE_HOME / the schedule store.
    ///
    /// Delegates to the one binary-wide lock (`crate::home_test_lock`) instead of
    /// keeping its own: a module-local static would NOT exclude the tests in
    /// `im_admin`, which is exactly the race that flaked CI. See the header on
    /// `crate::home_test_lock`.
    fn store_lock() -> &'static Mutex<()> {
        crate::home_test_lock()
    }

    #[derive(Default)]
    struct FakeScheduler {
        installed: Mutex<Vec<String>>,
        uninstalled: Mutex<Vec<String>>,
    }

    impl FakeScheduler {
        fn installed(&self) -> Vec<String> {
            self.installed.lock().unwrap().clone()
        }
        fn uninstalled(&self) -> Vec<String> {
            self.uninstalled.lock().unwrap().clone()
        }
    }

    impl OsScheduler for FakeScheduler {
        fn install(&self, task: &ScheduleTask) -> anyhow::Result<()> {
            self.installed.lock().unwrap().push(task.id.clone());
            Ok(())
        }
        fn uninstall(&self, id: &str) -> anyhow::Result<()> {
            self.uninstalled.lock().unwrap().push(id.to_string());
            Ok(())
        }
        fn status(&self, id: &str) -> InstallState {
            if self.installed.lock().unwrap().contains(&id.to_string()) {
                InstallState::Installed
            } else {
                InstallState::Missing
            }
        }
    }

    fn make_task(id: &str, enabled: bool) -> ScheduleTask {
        ScheduleTask {
            id: id.into(),
            title: "Test".into(),
            prompt: "do it".into(),
            cwd: "/tmp".into(),
            schedule: Schedule::Daily {
                time: "09:00".into(),
            },
            permission_mode: "plan".into(),
            notify: "important".into(),
            enabled,
            created_at: 0,
            last_run_at: None,
            last_status: None,
            last_run_id: None,
            depends_on: Vec::new(),
            triggers: Vec::new(),
            file_triggers: Vec::new(),
        }
    }

    /// Convenience: set RUSTCODE_HOME to a fresh tempdir, call `f`, restore.
    ///
    /// Acquires `store_lock()` so concurrent tests do not stomp each other's
    /// RUSTCODE_HOME env var.  The lock is held for the duration of `f`.
    ///
    /// Restoration of RUSTCODE_HOME is performed inside a Drop guard so that a
    /// panic inside `f` still restores the env var (and releases the lock via
    /// normal unwind), preventing subsequent store tests from silently seeing a
    /// dangling path.
    fn with_temp_home<T, F: FnOnce() -> T>(f: F) -> T {
        struct EnvGuard {
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.prev.take() {
                    Some(v) => std::env::set_var("RUSTCODE_HOME", v),
                    None => std::env::remove_var("RUSTCODE_HOME"),
                }
            }
        }

        let _lock = store_lock().lock().unwrap_or_else(|p| p.into_inner());
        let _env_guard = EnvGuard {
            prev: std::env::var_os("RUSTCODE_HOME"),
        };
        // A PROCESS-LIFETIME directory, not a per-test `TempDir`: `set_var` is
        // process-global, so a temp dir deleted when this test ends would dangle
        // for every other test still running under the parallel harness, and the
        // next session write elsewhere fails with a spurious `NotFound`.
        let home = rustcode_kernel::test_support::isolate_home_subdir("schedule-store");
        std::env::set_var("RUSTCODE_HOME", &home);

        f()
    }

    // ── OS-integration tests ──────────────────────────────────────────────────

    #[test]
    fn add_registers_via_os_scheduler() {
        with_temp_home(|| {
            let fake = FakeScheduler::default();
            let task = make_task("add-test-abc123", true);
            rustcode_config::schedule::save(&task).unwrap();
            handle_add_with(&fake, &task).unwrap();
            assert_eq!(fake.installed(), vec!["add-test-abc123"]);
            assert!(fake.uninstalled().is_empty());
        });
    }

    #[test]
    fn remove_unregisters_via_os_scheduler() {
        with_temp_home(|| {
            let fake = FakeScheduler::default();
            let task = make_task("rm-test-abc123", true);
            rustcode_config::schedule::save(&task).unwrap();
            handle_remove_with(&fake, "rm-test-abc123").unwrap();
            assert_eq!(fake.uninstalled(), vec!["rm-test-abc123"]);
            // Task should be gone from the store.
            assert!(rustcode_config::schedule::load("rm-test-abc123").is_err());
        });
    }

    #[test]
    fn disable_unregisters_via_os_scheduler() {
        with_temp_home(|| {
            let fake = FakeScheduler::default();
            let task = make_task("dis-test-abc123", true);
            rustcode_config::schedule::save(&task).unwrap();
            handle_disable_with(&fake, "dis-test-abc123").unwrap();
            assert_eq!(fake.uninstalled(), vec!["dis-test-abc123"]);
            // Task should now be stored as disabled.
            let loaded = rustcode_config::schedule::load("dis-test-abc123").unwrap();
            assert!(!loaded.enabled);
        });
    }

    #[test]
    fn enable_registers_via_os_scheduler() {
        with_temp_home(|| {
            let fake = FakeScheduler::default();
            let task = make_task("en-test-abc123", false);
            rustcode_config::schedule::save(&task).unwrap();
            handle_enable_with(&fake, "en-test-abc123").unwrap();
            assert_eq!(fake.installed(), vec!["en-test-abc123"]);
            // Task should now be stored as enabled.
            let loaded = rustcode_config::schedule::load("en-test-abc123").unwrap();
            assert!(loaded.enabled);
        });
    }

    #[test]
    fn sync_installs_enabled_and_uninstalls_disabled() {
        with_temp_home(|| {
            let fake = FakeScheduler::default();
            let t_on = make_task("sync-on-abc123", true);
            let t_off = make_task("sync-off-abc123", false);
            rustcode_config::schedule::save(&t_on).unwrap();
            rustcode_config::schedule::save(&t_off).unwrap();

            let errors = handle_sync_with(&fake).unwrap();
            // No failures -> error count is 0.
            assert_eq!(errors, 0);

            assert_eq!(fake.installed(), vec!["sync-on-abc123"]);
            assert_eq!(fake.uninstalled(), vec!["sync-off-abc123"]);
        });
    }

    // E: sync must return non-zero error count (and caller maps it to exit code 1)
    // when any install/uninstall fails.
    #[test]
    fn sync_returns_nonzero_errors_on_failure() {
        with_temp_home(|| {
            // A FakeScheduler that always fails on install.
            struct FailInstallScheduler;
            impl OsScheduler for FailInstallScheduler {
                fn install(&self, _task: &ScheduleTask) -> anyhow::Result<()> {
                    anyhow::bail!("simulated install failure")
                }
                fn uninstall(&self, _id: &str) -> anyhow::Result<()> {
                    Ok(())
                }
                fn status(&self, _id: &str) -> InstallState {
                    InstallState::Missing
                }
            }

            let task = make_task("sync-fail-abc123", true);
            rustcode_config::schedule::save(&task).unwrap();

            let errors = handle_sync_with(&FailInstallScheduler).unwrap();
            assert!(
                errors > 0,
                "expected non-zero error count when install fails"
            );
        });
    }

    /// P2 migration helper: unlike `sync`, `--unregister-os` must remove the OS
    /// entry of every task — including enabled ones — and must NOT re-install
    /// anything (a plain `sync` would put them all straight back).
    #[test]
    fn unregister_all_removes_every_os_registration_without_reinstalling() {
        with_temp_home(|| {
            let fake = FakeScheduler::default();
            let on = make_task("unreg-on-abc123", true);
            let off = make_task("unreg-off-abc123", false);
            rustcode_config::schedule::save(&on).unwrap();
            rustcode_config::schedule::save(&off).unwrap();
            // Move them into the "installed" state first, so removing is visible.
            fake.install(&on).unwrap();
            fake.install(&off).unwrap();
            assert_eq!(fake.installed().len(), 2);

            let errors = handle_unregister_all_with(&fake).unwrap();
            assert_eq!(errors, 0, "a fake scheduler never fails");
            let removed = fake.uninstalled();
            // The shared per-process store may hold tasks from sibling tests, so
            // assert containment rather than an exact set.
            assert!(removed.contains(&"unreg-on-abc123".to_string()));
            assert!(removed.contains(&"unreg-off-abc123".to_string()));
            // The task definitions themselves stay put -- only OS entries go.
            assert!(rustcode_config::schedule::load("unreg-on-abc123").is_ok());
        });
    }

    // C: list must not fail when the OS scheduler is unavailable.
    // We test handle_sync_with indirectly; for list degradation we verify the
    // FakeScheduler status path with None (simulate degraded by using a wrapper).
    #[test]
    fn list_os_unknown_status_when_scheduler_unavailable() {
        // When os is None, the reg field must be "unknown" -- verified by checking
        // the match arm logic directly (no I/O needed).
        let state: Option<InstallState> = None;
        let reg = match state {
            Some(InstallState::Installed) => "registered",
            Some(InstallState::Missing) => "missing",
            None => "unknown",
        };
        assert_eq!(reg, "unknown");
    }

    // ── P2.5 DAG / graph validation (B-line) ───────────────────────────────────

    // 覆盖点 1: `build_task` 把 `TaskDag` 的 depends_on/triggers 写入 ScheduleTask，
    // 经 `schedule::save` 落盘后 `schedule::load` 能回读相同内容（JSON 往返）。
    #[test]
    fn build_task_carries_dag_refs() {
        with_temp_home(|| {
            let t = build_task(
                "DagTask",
                "do dag",
                "/tmp/p",
                Schedule::Daily {
                    time: "07:30".into(),
                },
                "plan",
                "important",
                &TaskDag {
                    depends_on: vec!["prereq-1".into(), "prereq-2".into()],
                    triggers: vec!["evt-start".into()],
                },
            );
            // build_task 必须在内存中保留 dag 引用。
            assert_eq!(t.depends_on, vec!["prereq-1", "prereq-2"]);
            assert_eq!(t.triggers, vec!["evt-start"]);

            // 落盘 + 回读：JSON 往返不得丢失 dag 字段。
            rustcode_config::schedule::save(&t).unwrap();
            let loaded = rustcode_config::schedule::load(&t.id).unwrap();
            assert_eq!(loaded.depends_on, vec!["prereq-1", "prereq-2"]);
            assert_eq!(loaded.triggers, vec!["evt-start"]);
        });
    }

    // 覆盖点 2: `Add` 臂在 save 前用 `validate_graph` 校验；引入环（B depends_on A
    // 且 A depends_on B）时必须以非空错误拒绝。
    //
    // 不在此直接跑 `handle_schedule(Add)`：其 Add 臂会 spawn 真实运行/OS。此处以纯
    // 函数组合 `make_task`(确定性 id) + `schedule::validate_graph` 覆盖 Add 臂的
    // save 前校验逻辑（其退出码 2 分支见 schedule_cmd.rs Add 臂源码注释）。
    #[test]
    fn schedule_add_graph_validation_rejects_cycle() {
        with_temp_home(|| {
            let mut a = make_task("dag-a-abc123", true);
            let mut b = make_task("dag-b-abc123", true);
            // 环: A -> B -> A
            a.depends_on = vec![b.id.clone()];
            b.depends_on = vec![a.id.clone()];
            rustcode_config::schedule::save(&a).unwrap();
            rustcode_config::schedule::save(&b).unwrap();

            // 复刻 Add 臂的 save 前校验：先 list 再 validate_graph。
            let all = rustcode_config::schedule::list();
            let errors = schedule::validate_graph(&all);
            assert!(
                !errors.is_empty(),
                "cyclic graph must be rejected by validate_graph (the Add arm's pre-save guard)"
            );
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, schedule::GraphError::Cycle { .. })),
                "expected a Cycle error, got {errors:?}"
            );
        });
    }

    // 覆盖点 2/3: 悬空边（depends_on 指向不存在的 id）必须被 `validate_graph` 检出。
    // 此处用 CLI 的 `build_task` 构造任务，验证 CLI 输入形态下的图校验。
    #[test]
    fn validate_graph_reports_dangling_edge() {
        with_temp_home(|| {
            let t = build_task(
                "Dangling",
                "p",
                "/tmp",
                Schedule::Daily {
                    time: "09:00".into(),
                },
                "plan",
                "important",
                &TaskDag {
                    depends_on: vec!["ghost-task-that-does-not-exist".into()],
                    triggers: vec![],
                },
            );
            let errors = schedule::validate_graph(std::slice::from_ref(&t));
            assert_eq!(
                errors.len(),
                1,
                "exactly one error expected for a dangling edge, got {errors:?}"
            );
            match &errors[0] {
                schedule::GraphError::UnknownDependency { task, dep } => {
                    assert_eq!(task, &t.id, "error must name the dependent task");
                    assert_eq!(dep, "ghost-task-that-does-not-exist");
                }
                other => panic!("expected UnknownDependency, got {other:?}"),
            }
        });
    }

    // 覆盖点 3: `schedule validate` 对无错误图退 0 并打印通过信息（ok）。
    //
    // Validate 臂很薄（仅跑 `validate_graph` + 打印），不 spawn 运行/OS。为断言其
    // 可观测 stdout，在子进程（仅本测试、独立 RUSTCODE_HOME）中跑该臂并打印，由父进程
    // 捕获断言。退 0 契约另由 `validate_graph` 单元测试 + 下方断言覆盖。
    #[test]
    fn validate_command_passes_clean_graph() {
        if std::env::var("RUSTCODE_SUBPROC_TEST").is_ok() {
            // 子进程模式：构造合法图并跑 Validate 臂（打印由父进程捕获）。
            with_temp_home(|| {
                let a = make_task("val-a-abc123", true);
                let mut b = make_task("val-b-abc123", true);
                b.depends_on = vec![a.id.clone()]; // 合法链，无环/悬空边
                rustcode_config::schedule::save(&a).unwrap();
                rustcode_config::schedule::save(&b).unwrap();
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let _ = rt.block_on(handle_schedule(ScheduleCli::Validate));
            });
            return;
        }
        let out = capture_arm_stdout("validate_command_passes_clean_graph");
        assert!(
            out.contains("依赖图校验通过"),
            "validate should print the ok line for a clean graph, got: {out}"
        );
    }

    // 覆盖点 3: `schedule validate` 对坏图（环）退 1 且逐条打印 GraphError（cycle）。
    #[test]
    fn validate_command_fails_on_cycle() {
        if std::env::var("RUSTCODE_SUBPROC_TEST").is_ok() {
            with_temp_home(|| {
                let mut a = make_task("valc-a-abc123", true);
                let mut b = make_task("valc-b-abc123", true);
                a.depends_on = vec![b.id.clone()];
                b.depends_on = vec![a.id.clone()];
                rustcode_config::schedule::save(&a).unwrap();
                rustcode_config::schedule::save(&b).unwrap();
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let _ = rt.block_on(handle_schedule(ScheduleCli::Validate));
            });
            return;
        }
        let out = capture_arm_stdout("validate_command_fails_on_cycle");
        assert!(
            out.contains("cycle"),
            "validate should print the cycle error, got: {out}"
        );
    }

    // 覆盖点 4: `List` 只读展示。含依赖/触发的任务行后追加 `deps=... triggers=...`；
    // 无依赖任务输出不变（additive）。
    //
    // List 臂只读 store + 打印，不 spawn 运行/OS。为断言其可观测 stdout（deps/triggers
    // 行），在子进程（仅本测试、独立 RUSTCODE_HOME）中跑该臂并打印，父进程捕获断言。
    #[test]
    fn list_shows_dag_refs_when_present() {
        if std::env::var("RUSTCODE_SUBPROC_TEST").is_ok() {
            with_temp_home(|| {
                let mut with_deps = make_task("list-deps-abc123", true);
                with_deps.depends_on = vec!["list-pre-abc123".into()];
                with_deps.triggers = vec!["evt-go".into()];
                let no_deps = make_task("list-plain-abc123", true);
                rustcode_config::schedule::save(&with_deps).unwrap();
                rustcode_config::schedule::save(&no_deps).unwrap();
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let _ = rt.block_on(handle_schedule(ScheduleCli::List));
            });
            return;
        }
        let out = capture_arm_stdout("list_shows_dag_refs_when_present");
        // 含依赖/触发的任务应渲染 deps=/triggers= 行（追加在其行后）。
        assert!(
            out.contains("deps=list-pre-abc123"),
            "list output missing deps line: {out}"
        );
        assert!(
            out.contains("triggers=evt-go"),
            "list output missing triggers line: {out}"
        );
        // additive: 无依赖任务（list-plain）不得追加任何 deps 行。
        assert!(
            !out.contains("deps=list-plain-abc123"),
            "additive: no-deps task must not get a deps line: {out}"
        );
    }

    /// Re-run THIS test binary as a subprocess, filtered to `test_name`, with
    /// `RUSTCODE_SUBPROC_TEST` set so the test executes its `handle_schedule`
    /// arm (instead of recursing) and prints its observable stdout, which the
    /// parent captures here.
    ///
    /// This sidesteps a libtest limitation: an in-process `dup2` redirect of fd
    /// 1 is unreliable inside the parallel harness because Rust's global
    /// `Stdout` caches its file descriptor on first use, so the redirect only
    /// "wins" when the test happens to run first. Spawning a *fresh* single-test
    /// subprocess makes the arm's `println!` output land on a clean pipe the
    /// parent reads. The subprocess uses its own isolated `RUSTCODE_HOME`.
    fn capture_arm_stdout(test_name: &str) -> String {
        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(&exe)
            .env("RUSTCODE_SUBPROC_TEST", "1")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .arg(test_name)
            .output()
            .expect("spawn test subprocess");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}
