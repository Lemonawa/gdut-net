//! 安装/修复/启动服务的工作流（后台线程 + 步骤事件 + 失败回滚）。

use std::sync::mpsc::Sender;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::service::{
    self, capture_prev_service, Credential, InstallRequest as ServiceInstallRequest,
};
use crate::setup::{config_path, install_dir};

/// 失败回滚实情由 `service` 定义；UI 继续以 `work::RollbackOutcome` 引用。
pub use crate::service::RollbackOutcome;

/// 工作线程 → UI 的事件（步骤开始 / 步骤完成 / 整体结果）。
/// 步骤事件都带 `key`（稳定英文标识：UI 匹配、silent 输出）与 `label`（中文 UI 文案）。
pub enum Ev {
    Step {
        key: &'static str,
        label: String,
    },
    StepDone {
        key: &'static str,
        label: String,
    },
    /// 带结局的一步（卸载报告翻译用）：UI 按 Done/Skipped/Failed 选 ✓/跳过/失败 文案。
    StepFinished {
        key: &'static str,
        label: String,
        outcome: StepOutcome,
    },
    /// 工作流结束：`result` 是安装结果，`rollback` 是回滚实情。
    /// UI / silent 必须按 `rollback` 陈述，不得默认"已回滚"。
    Done {
        result: Result<(), String>,
        rollback: RollbackOutcome,
    },
}

// ---- 步骤键：UI 按 key 匹配步骤行；silent 经 `step_label_en(key)` 输出英文 ----

pub const STEP_STOP_SERVICE: &str = "stop_service";
pub const STEP_UNPACK: &str = "unpack";
pub const STEP_INSTALL_CORE: &str = "install_core";
pub const STEP_SHELL_INTEGRATION: &str = "shell_integration";
pub const STEP_START_SERVICE: &str = "start_service";
pub const STEP_WAIT_DIAL: &str = "wait_dial";
pub const STEP_UNINSTALL_STOP_SERVICE: &str = "uninstall_stop_service";
/// 报告四行键由 `service` 定义（`UninstallReport::rows`），重导出供 UI/silent 使用。
pub use crate::service::{
    STEP_UNINSTALL_AUTOSTART, STEP_UNINSTALL_ENTROPY, STEP_UNINSTALL_EVENT_SOURCE,
    STEP_UNINSTALL_SERVICE,
};
pub const STEP_UNINSTALL_PURGE: &str = "uninstall_purge";
pub const STEP_UNINSTALL_REMOVE_DIR: &str = "uninstall_remove_dir";

/// 步骤键 → 英文一行（silent 控制台输出；GBK 控制台防乱码）。
/// 未知键原样返回（不假装认识）；中文只留在 label 里，供 GUI 使用。
pub fn step_label_en(key: &str) -> &str {
    match key {
        STEP_STOP_SERVICE => "Stop old service",
        STEP_UNPACK => "Unpack files",
        STEP_INSTALL_CORE => "Write config and register service",
        STEP_SHELL_INTEGRATION => "Create Start Menu shortcuts",
        STEP_START_SERVICE => "Start service",
        STEP_WAIT_DIAL => "Wait for dial result",
        STEP_UNINSTALL_STOP_SERVICE => "Stop service",
        STEP_UNINSTALL_SERVICE => "Remove service",
        STEP_UNINSTALL_EVENT_SOURCE => "Remove event source",
        STEP_UNINSTALL_ENTROPY => "Remove encryption key",
        STEP_UNINSTALL_AUTOSTART => "Remove tray autostart",
        STEP_UNINSTALL_PURGE => "Delete config and logs",
        STEP_UNINSTALL_REMOVE_DIR => "Remove install directory",
        other => other,
    }
}

/// `service::Step` 的 UI 侧镜像（Ev 不直接持有 service 内部类型）。
pub enum StepOutcome {
    Done,
    Skipped,
    Failed(String),
}

fn emit(tx: &Sender<Ev>, ev: Ev) {
    let _ = tx.send(ev);
}

/// 发一条步骤开始事件（key 为稳定英文标识，label 为中文 UI 文案）。
fn step(tx: &Sender<Ev>, key: &'static str, label: &str) {
    emit(
        tx,
        Ev::Step {
            key,
            label: label.to_string(),
        },
    );
}

/// 发一条步骤完成事件。
fn step_done(tx: &Sender<Ev>, key: &'static str, label: &str) {
    emit(
        tx,
        Ev::StepDone {
            key,
            label: label.to_string(),
        },
    );
}

/// 发一条带结局的步骤事件（卸载报告翻译）。
fn step_finished(tx: &Sender<Ev>, key: &'static str, label: &str, outcome: StepOutcome) {
    emit(
        tx,
        Ev::StepFinished {
            key,
            label: label.to_string(),
            outcome,
        },
    );
}

/// 打包版与开发目录使用同一套清单校验。复制安装器时复用已校验的源文件。
fn stage_payload(
    files: &mut crate::install_files::InstallFiles,
    dir: &std::path::Path,
) -> Result<()> {
    let exe = std::env::current_exe()?;
    let bytes = std::fs::read(&exe)?;
    let entries = match crate::payload::unpack(&bytes)? {
        Some(entries) => entries,
        None => {
            let source = exe.parent().context("No setup directory")?.join("payload");
            crate::packaging::collect_dir(&source).with_context(|| {
                format!("Not packed and no dev payload dir at {}", source.display())
            })?
        }
    };
    crate::packaging::validate_install_payload(&entries)?;
    for entry in entries {
        files
            .stage(&dir.join(&entry.name), &entry.data)
            .with_context(|| format!("Failed to stage {}", entry.name))?;
    }
    let dest = crate::paths::setup_exe();
    if !matches!((exe.canonicalize(), dest.canonicalize()), (Ok(a), Ok(b)) if a == b) {
        files
            .stage(&dest, &bytes)
            .context("Failed to stage setup executable")?;
    }
    Ok(())
}

/// 杀掉旧托盘进程（镜像名 gdut-net.exe，不会命中 setup 自身）。
pub(crate) fn kill_tray() {
    use std::os::windows::process::CommandExt as _;
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/IM", "gdut-net.exe"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .status();
}

/// 安装/修复：预检和暂存 → 停旧服务 → 替换文件 → 注册 → 确认启动。
pub fn spawn_install(tx: Sender<Ev>, student_id: String, password: Option<String>) {
    std::thread::Builder::new()
        .name("gdut-net-setup-install".into())
        .spawn(move || run_install(tx, student_id, password))
        .expect("Failed to spawn install thread");
}

fn run_install(tx: Sender<Ev>, student_id: String, password: Option<String>) {
    let dir = install_dir();
    let prev = capture_prev_service();
    let request = ServiceInstallRequest {
        cfg_path: config_path(),
        student_id: Some(student_id),
        credential: password.map_or(Credential::KeepExisting, Credential::Plain),
        service_exe: crate::paths::install_exe(),
        tray_exe: crate::paths::install_exe(),
    };
    let preflight = service::prepare_install(request, &prev).and_then(|mut prepared| {
        stage_payload(&mut prepared.files, &dir)?;
        Ok(prepared)
    });
    let mut prepared = match preflight {
        Ok(prepared) => prepared,
        Err(error) => {
            emit(
                &tx,
                Ev::Done {
                    result: Err(format!("{error:#}")),
                    rollback: RollbackOutcome::NotNeeded,
                },
            );
            return;
        }
    };

    let result: Result<()> = (|| {
        step(&tx, STEP_STOP_SERVICE, "停止旧服务");
        service::stop_service(Duration::from_secs(16))?;
        kill_tray();
        step_done(&tx, STEP_STOP_SERVICE, "停止旧服务");

        step(&tx, STEP_UNPACK, "安装文件");
        prepared.files.publish()?;
        step_done(&tx, STEP_UNPACK, "安装文件");

        step(&tx, STEP_INSTALL_CORE, "注册拨号和服务");
        prepared.register(false)?;
        step_done(&tx, STEP_INSTALL_CORE, "注册拨号和服务");

        step(&tx, STEP_SHELL_INTEGRATION, "创建开始菜单快捷方式");
        prepared.install_shell(&dir, env!("CARGO_PKG_VERSION"))?;
        step_done(&tx, STEP_SHELL_INTEGRATION, "创建开始菜单快捷方式");

        step(&tx, STEP_START_SERVICE, "启动服务");
        if let Err(error) = service::start_service() {
            // StartService may have succeeded before a status query or startup timed out.
            if let Err(stop) = service::stop_service(Duration::from_secs(16)) {
                return Err(error.context(format!("Failed to stop new service: {stop:#}")));
            }
            return Err(error);
        }
        if let Err(e) = service::set_recovery_actions() {
            log::warn!("Failed to set service recovery actions (ignored): {e:#}");
        }
        step_done(&tx, STEP_START_SERVICE, "启动服务");
        Ok(())
    })();

    let rollback = match &result {
        Ok(()) => {
            prepared.files.commit();
            RollbackOutcome::NotNeeded
        }
        Err(error) => {
            log::error!("Install failed (rolling back): {error:#}");
            prepared.rollback(&prev)
        }
    };
    emit(
        &tx,
        Ev::Done {
            result: result.map_err(|e| format!("{e:#}")),
            rollback,
        },
    );
}

pub fn spawn_uninstall(tx: Sender<Ev>, purge: bool, remove_dir: bool) {
    std::thread::Builder::new()
        .name("gdut-net-setup-uninstall".into())
        .spawn(move || run_uninstall(tx, purge, remove_dir))
        .expect("Failed to spawn uninstall thread");
}

fn run_uninstall(tx: Sender<Ev>, purge: bool, remove_dir: bool) {
    let result: Result<()> = (|| {
        step(&tx, STEP_UNINSTALL_STOP_SERVICE, "停止服务");
        service::stop_service(Duration::from_secs(16))?;
        kill_tray();
        step_done(&tx, STEP_UNINSTALL_STOP_SERVICE, "停止服务");

        // uninstall_core 返回分步报告；按规范行序（service::rows）逐行翻译成 UI 行。
        let report = service::uninstall_core(&config_path(), purge)?;
        for (key, step) in report.rows() {
            step_finished(&tx, key, label_zh(key), outcome_of(step));
        }
        if let Some(purge_step) = report.purge {
            step_finished(
                &tx,
                STEP_UNINSTALL_PURGE,
                "删除配置与日志",
                outcome_of(purge_step.step),
            );
        }

        if remove_dir {
            step(&tx, STEP_UNINSTALL_REMOVE_DIR, "移除安装目录");
            crate::shell::schedule_install_dir_removal(&install_dir())?;
            step_done(&tx, STEP_UNINSTALL_REMOVE_DIR, "移除安装目录");
        }
        Ok(())
    })();

    match result {
        Ok(()) => emit(
            &tx,
            Ev::Done {
                result: Ok(()),
                rollback: RollbackOutcome::NotNeeded,
            },
        ),
        Err(e) => {
            log::error!("Uninstall failed: {e:#}");
            emit(
                &tx,
                Ev::Done {
                    result: Err(format!("{e:#}")),
                    rollback: RollbackOutcome::NotNeeded,
                },
            );
        }
    }
}

/// 报告四行键 → 中文 UI 文案（silent 用 `step_label_en`，不经过这里）。
fn label_zh(key: &str) -> &str {
    match key {
        service::STEP_UNINSTALL_SERVICE => "移除服务",
        service::STEP_UNINSTALL_EVENT_SOURCE => "移除事件源",
        service::STEP_UNINSTALL_ENTROPY => "移除加密密钥",
        service::STEP_UNINSTALL_AUTOSTART => "移除托盘自启",
        other => other,
    }
}

/// `service::Step` → UI 结局（Failed 保留原因文本）。
fn outcome_of(step: service::Step) -> StepOutcome {
    match step {
        service::Step::Done => StepOutcome::Done,
        service::Step::Skipped => StepOutcome::Skipped,
        service::Step::Failed(e) => StepOutcome::Failed(e),
    }
}

/// 启动服务并等待连接（≤25s），复用单条 IPC 会话接收快照，结果经 Ev 回报。
pub fn spawn_start_service(tx: Sender<Ev>) {
    std::thread::Builder::new()
        .name("gdut-net-setup-start".into())
        .spawn(move || {
            step(&tx, STEP_START_SERVICE, "启动 gdut-net 服务");
            let result: Result<()> = (|| {
                service::start_service()?;
                step_done(&tx, STEP_START_SERVICE, "启动 gdut-net 服务");
                step(&tx, STEP_WAIT_DIAL, "等待拨号结果");
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let status = rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(25), async {
                        loop {
                            let Ok(mut session) = crate::ipc::session::Session::connect().await
                            else {
                                tokio::time::sleep(Duration::from_millis(500)).await;
                                continue;
                            };
                            while let Ok(s) = session.next_snapshot().await {
                                use crate::ipc::protocol::SessionStatus::*;
                                if s.wired_link_down()
                                    || matches!(s.status, Connected | Backoff | AuthFail)
                                {
                                    return s;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    })
                    .await
                });
                match status {
                    Ok(s) => {
                        step_done(
                            &tx,
                            STEP_WAIT_DIAL,
                            &format!("有线状态（{}）", crate::status::wired_status_zh(&s)),
                        );
                        Ok(())
                    }
                    Err(_) => bail!("25s 内未读到服务状态"),
                }
            })();
            emit(
                &tx,
                Ev::Done {
                    result: result.map_err(|e| format!("{e:#}")),
                    rollback: RollbackOutcome::NotNeeded,
                },
            );
        })
        .expect("Failed to spawn start-service thread");
}
