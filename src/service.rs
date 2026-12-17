//! Windows 服务：install / uninstall / service_main。
//!
//! install：管理员校验 → 凭据（DPAPI）→ 拨号条目 → 创建服务（自启动 + 3 段失败恢复）→
//! Event Source 注册表。uninstall 全程幂等宽容。service_main 走 windows-service 分发器，
//! Stop 事件经 CancellationToken 通知运行时退出。
//!
//! 仅 Windows 编译，以 `cargo check --target x86_64-pc-windows-msvc` 验证。

#[cfg(windows)]
mod win {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Context, Result};
    use tokio_util::sync::CancellationToken;
    use windows::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS};
    use windows::Win32::UI::Shell::IsUserAnAdmin;
    use windows_service::service::{
        ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
        ServiceErrorControl, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
        ServiceStartType, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{
        self, ServiceControlHandlerResult, ServiceStatusHandle,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_service::{define_windows_service, service_dispatcher};

    use super::SERVICE_NAME;
    use crate::config::Config;
    use crate::eventlog;
    use crate::install_files::InstallFiles;

    const RESET_PERIOD_SECS: u64 = 86400;
    /// uninstall 轮询 Stopped 的总时限。
    const STOP_TIMEOUT: Duration = Duration::from_secs(10);

    define_windows_service!(ffi_service_main, service_run);

    /// 安装凭据来源：Plain 为明文（立即 DPAPI 加密）；KeepExisting 复用配置里的密文。
    pub enum Credential {
        Plain(String),
        KeepExisting,
    }

    /// install 的显式输入：exe 路径由调用方给（setup 场景 current_exe 是 setup 自己）。
    pub struct InstallRequest {
        pub cfg_path: PathBuf,
        pub student_id: Option<String>,
        pub credential: Credential,
        pub service_exe: PathBuf,
        pub tray_exe: PathBuf,
    }

    pub struct InstallOutcome {
        pub cfg_path: PathBuf,
        /// true = 服务已存在、配置被刷新（CLI 回显旧行）；false = 新建。
        pub service_refreshed: bool,
    }

    /// 安装态查询结果（setup 维护页 / 失败回滚用）。
    /// `service_exe: None` = 服务存在但配置读取失败、路径未知——调用方
    /// 不得据此删除服务，也不得把它当"未安装"处理。
    pub enum InstallState {
        NotInstalled,
        Installed {
            service_exe: Option<PathBuf>,
            version: Option<String>,
        },
        /// SCM 不可达或查询失败（非"不存在"）：既不能当已安装，也不能当未安装。
        Unknown,
    }

    /// 卸载分步结果：Done=执行成功，Skipped=幂等跳过，Failed=失败但被容忍。
    #[derive(Clone)]
    pub enum Step {
        Done,
        Skipped,
        Failed(String),
    }

    /// purge 步骤结果（目录供调用方回显）。
    pub struct PurgeStep {
        pub dir: PathBuf,
        pub step: Step,
    }

    /// 卸载分步报告：uninstall_core 不打印，由 CLI/setup 渲染。
    pub struct UninstallReport {
        pub service: Step,
        pub event_source: Step,
        pub entropy: Step,
        pub autostart: Step,
        pub purge: Option<PurgeStep>,
    }

    /// 四个卸载步骤键（GUI/silent/报告行共用；`setup::work` 重导出）。
    pub const STEP_UNINSTALL_SERVICE: &str = "uninstall_service";
    pub const STEP_UNINSTALL_EVENT_SOURCE: &str = "uninstall_event_source";
    pub const STEP_UNINSTALL_ENTROPY: &str = "uninstall_entropy";
    pub const STEP_UNINSTALL_AUTOSTART: &str = "uninstall_autostart";

    impl UninstallReport {
        /// 规范行序（服务/事件源/密钥/自启），GUI 与 silent 共用。
        pub fn rows(&self) -> [(&'static str, Step); 4] {
            [
                (STEP_UNINSTALL_SERVICE, self.service.clone()),
                (STEP_UNINSTALL_EVENT_SOURCE, self.event_source.clone()),
                (STEP_UNINSTALL_ENTROPY, self.entropy.clone()),
                (STEP_UNINSTALL_AUTOSTART, self.autostart.clone()),
            ]
        }
    }

    /// 安装前服务状态（回滚依据）。
    pub enum PrevService {
        /// 没有服务：失败时删除本次可能新建的服务（不存在视为成功）。
        None,
        /// 完整原始命令行与启动/运行状态：失败时精确恢复。
        Known {
            command: PathBuf,
            start_type: ServiceStartType,
            was_running: bool,
        },
        /// 有服务但路径读不出（或查询失败）：失败时不碰注册，也绝不删除；尽力重新启动服务。
        Unknown,
    }

    /// 失败后的回滚实情（UI/silent 据此说真话）。
    #[derive(Clone)]
    pub enum RollbackOutcome {
        /// 没有需要回滚的改动（安装成功，或失败发生在任何改动之前）。
        NotNeeded,
        /// 旧服务注册已恢复（或本次新建的服务已删除）；旧服务已尽力启动。
        Restored,
        /// 服务原本存在但路径读不出：注册未改动（绝不删除），已尽力重新启动服务。
        RestoredUnknown,
        /// 回滚动作失败（含恢复注册后启动失败）。
        Failed(String),
    }

    /// 安装核心失败：原始错误 + 已执行的回滚实情（调用方照实陈述）。
    pub struct InstallFailure {
        pub error: anyhow::Error,
        pub rollback: RollbackOutcome,
    }

    /// install 入口（`gdut-net install [--keep-password]`）：提示与输出在壳内，核心不打印。
    pub fn install(cfg_path: &Path, password_stdin: bool, keep_password: bool) -> Result<()> {
        require_admin()?;
        if keep_password && password_stdin {
            bail!("--keep-password cannot be combined with --password-stdin");
        }
        let credential = if keep_password {
            // 明文不落盘、不打印；复用密文也要先验证可解密（错配早报错）。
            Credential::KeepExisting
        } else if password_stdin {
            Credential::Plain(read_stdin_password()?)
        } else {
            Credential::Plain(rpassword::prompt_password("Enter password: ")?)
        };
        // 旧逻辑：配置缺失或学号为空时才提示；管道安装携带既有配置，不提示。
        let student_id = if Config::load(cfg_path)
            .map(|c| c.account.student_id.trim().is_empty())
            .unwrap_or(true)
        {
            Some(prompt_nonempty("Enter student ID: ")?)
        } else {
            None
        };
        // 安装前状态是回滚的唯一依据；core 失败时 service 负责回滚并回报实情。
        let prev = capture_prev_service();
        let outcome = match install_with_rollback(
            InstallRequest {
                cfg_path: cfg_path.to_path_buf(),
                student_id,
                credential,
                service_exe: std::env::current_exe()?,
                tray_exe: std::env::current_exe()?,
            },
            &prev,
        ) {
            Ok(outcome) => outcome,
            Err(f) => {
                // 失败路径新行（成功输出逐字不变）；回滚实情逐行照实打印（英文）。
                eprintln!("Install failed: {}", f.error);
                if let Some(line) = rollback_line_en(&f.rollback) {
                    eprintln!("{line}");
                }
                return Err(f.error);
            }
        };

        // 旧输出逐字保留（服务已存在时先回显 create_service 的旧行）；拨号条目信息从落盘配置重读。
        if outcome.service_refreshed {
            println!("Service already exists, config refreshed");
        }
        let cfg = Config::load(&outcome.cfg_path)?;
        println!("Tray autostart: HKCU\\...\\Run\\gdut-net-tray");
        println!("Install complete:");
        println!("  Service: {SERVICE_NAME} (auto-start, restart on failure 5s/30s/60s)");
        println!("  Config: {}", outcome.cfg_path.display());
        println!(
            "  Dial entry: {} ({})",
            cfg.dial.entry_name, cfg.dial.pbk_path
        );
        println!("Start service: net start {SERVICE_NAME}");
        println!("Note: after reinstall with new password, run net stop {SERVICE_NAME} && net start {SERVICE_NAME} to apply");
        Ok(())
    }

    pub(crate) struct PreparedInstall {
        pub(crate) files: InstallFiles,
        cfg: Config,
        cfg_path: PathBuf,
        service_exe: PathBuf,
        tray_exe: PathBuf,
        password: String,
        previous_account: Option<crate::config::Account>,
        pbk_existed: bool,
        prev_pbk: Option<Vec<u8>>,
        entry_written: bool,
        credentials_written: bool,
        prev_autostart: Option<String>,
        autostart_written: bool,
        shell_backup: Option<crate::shell::ShellBackup>,
        shell_written: bool,
    }

    /// 在停止旧服务前完成配置校验、DPAPI 和所有待写文件的准备。
    pub(crate) fn prepare_install(
        req: InstallRequest,
        prev: &PrevService,
    ) -> Result<PreparedInstall> {
        if matches!(prev, PrevService::Unknown) {
            bail!("Cannot read the existing service state for rollback");
        }
        let mut cfg = if req.cfg_path.try_exists()? {
            Config::load(&req.cfg_path)?
        } else {
            Config::default()
        };
        let previous_account = cfg.account.clone();
        let password = match &req.credential {
            Credential::Plain(p) => {
                if p.is_empty() {
                    bail!("Password must not be empty");
                }
                p.clone()
            }
            Credential::KeepExisting => {
                if cfg.account.password_blob.is_empty() {
                    bail!("No stored password to keep (config has no password_blob)");
                }
                crate::crypto::unprotect(&cfg.account.password_blob)
                    .context("Stored password cannot be decrypted (entropy/config mismatch)")?
            }
        };
        if let Some(id) = req.student_id {
            if !id.trim().is_empty() {
                cfg.account.student_id = id;
            }
        }
        if cfg.account.student_id.trim().is_empty() {
            bail!("Student ID must not be empty");
        }
        // 存量配置迁移：旧版 http_probe_url=9.9.9.9 被校园网墙，自动升级为 223.5.5.5
        if cfg.dial.http_probe_url == "http://9.9.9.9" {
            cfg.dial.http_probe_url = "http://223.5.5.5".into();
            log::info!("Auto-migrated http_probe_url: 9.9.9.9 -> 223.5.5.5");
        }
        match &req.credential {
            // Plain 才重写密文；KeepExisting 原样保留（重加密无意义且多一次 DPAPI 调用）。
            Credential::Plain(_) => cfg.account.password_blob = crate::crypto::protect(&password)?,
            Credential::KeepExisting => {}
        }
        cfg.validate()?;
        let previous_account = (!previous_account.password_blob.is_empty()
            && (previous_account.student_id != cfg.account.student_id
                || previous_account.password_blob != cfg.account.password_blob))
            .then_some(previous_account);
        let pbk_path = Path::new(&cfg.dial.pbk_path);
        let pbk_existed = pbk_path
            .try_exists()
            .with_context(|| format!("Failed to inspect {}", pbk_path.display()))?;
        let prev_pbk = if pbk_existed {
            Some(
                std::fs::read(pbk_path)
                    .with_context(|| format!("Failed to read {}", pbk_path.display()))?,
            )
        } else {
            None
        };
        let prev_autostart = crate::tray::read_autostart()
            .context("Failed to read existing tray autostart for rollback")?;
        let mut files = InstallFiles::default();
        files
            .stage(&req.cfg_path, toml::to_string_pretty(&cfg)?.as_bytes())
            .context("Failed to stage configuration")?;
        Ok(PreparedInstall {
            files,
            cfg,
            cfg_path: req.cfg_path,
            service_exe: req.service_exe,
            tray_exe: req.tray_exe,
            password,
            previous_account,
            pbk_existed,
            prev_pbk,
            entry_written: false,
            credentials_written: false,
            prev_autostart,
            autostart_written: false,
            shell_backup: None,
            shell_written: false,
        })
    }

    impl PreparedInstall {
        pub(crate) fn register(&mut self, arm_recovery: bool) -> Result<InstallOutcome> {
            let cfg = &self.cfg;
            if let Some(parent) = Path::new(&cfg.dial.pbk_path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::ras::ensure_entry(&cfg.dial.pbk_path, &cfg.dial.entry_name)?;
            self.entry_written = true;
            crate::ras::set_credentials(
                &cfg.dial.pbk_path,
                &cfg.dial.entry_name,
                &cfg.account.student_id,
                &self.password,
            )?;
            self.credentials_written = true;

            let service_refreshed = create_service(&self.cfg_path, &self.service_exe)
                .context("Failed to create/update service")?;
            if arm_recovery {
                if let Err(e) = set_recovery_actions() {
                    log::warn!("Failed to set service recovery actions (ignored): {e:#}");
                }
            } else if service_refreshed {
                if let Err(e) = clear_recovery_actions() {
                    log::warn!("Failed to pause service recovery actions (ignored): {e:#}");
                }
            }
            if let Err(e) = eventlog::register_source() {
                log::warn!("Failed to register event source (ignored): {e:#}");
            }
            crate::tray::register_autostart(&self.tray_exe)?;
            self.autostart_written = true;
            Ok(InstallOutcome {
                cfg_path: self.cfg_path.clone(),
                service_refreshed,
            })
        }

        pub(crate) fn install_shell(&mut self, dir: &Path, version: &str) -> Result<()> {
            self.shell_backup = Some(crate::shell::capture_shell_backup());
            self.shell_written = true;
            crate::shell::install_shell_integration(dir, version)
        }

        /// 旧程序和配置恢复后才能重启旧服务。保留所有失败详情，便于手动恢复。
        pub(crate) fn rollback(mut self, prev: &PrevService) -> RollbackOutcome {
            let mut failures = Vec::new();
            if let Err(e) = self.files.rollback() {
                failures.push(format!("{e:#}"));
            }
            if self.credentials_written {
                let dial = &self.cfg.dial;
                if let Some(account) = &self.previous_account {
                    if let Err(e) =
                        crate::crypto::unprotect(&account.password_blob).and_then(|password| {
                            crate::ras::set_credentials(
                                &dial.pbk_path,
                                &dial.entry_name,
                                &account.student_id,
                                &password,
                            )
                        })
                    {
                        failures.push(format!("Failed to restore RAS credentials: {e:#}"));
                    }
                } else if !self.pbk_existed {
                    if let Err(e) = crate::ras::clear_credentials(&dial.pbk_path, &dial.entry_name)
                    {
                        failures.push(format!("Failed to clear RAS credentials: {e:#}"));
                    }
                }
            }
            if self.entry_written {
                let pbk_path = Path::new(&self.cfg.dial.pbk_path);
                if let Some(bytes) = &self.prev_pbk {
                    if let Err(e) = std::fs::write(pbk_path, bytes) {
                        failures.push(format!("Failed to restore {}: {e}", pbk_path.display()));
                    }
                } else if !self.pbk_existed {
                    match std::fs::remove_file(pbk_path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            failures.push(format!("Failed to remove {}: {e}", pbk_path.display()));
                        }
                    }
                }
            }
            if self.autostart_written {
                if let Err(e) = crate::tray::restore_autostart(self.prev_autostart.as_deref()) {
                    failures.push(format!("Failed to restore tray autostart: {e:#}"));
                }
            }
            if self.shell_written {
                if let Some(backup) = &self.shell_backup {
                    if let Err(e) = backup.restore() {
                        failures.push(format!("Failed to restore shell integration: {e:#}"));
                    }
                }
            }
            let outcome = restore_service(prev, failures.is_empty());
            if failures.is_empty() {
                return outcome;
            }
            if let RollbackOutcome::Failed(e) = outcome {
                failures.push(e);
            }
            RollbackOutcome::Failed(failures.join("; "))
        }
    }

    pub fn install_core(req: InstallRequest) -> Result<InstallOutcome> {
        install_with_rollback(req, &capture_prev_service()).map_err(|failure| failure.error)
    }

    pub fn install_with_rollback(
        req: InstallRequest,
        prev: &PrevService,
    ) -> Result<InstallOutcome, InstallFailure> {
        let mut prepared = prepare_install(req, prev).map_err(|error| InstallFailure {
            error,
            rollback: RollbackOutcome::NotNeeded,
        })?;
        match prepared
            .files
            .publish()
            .and_then(|()| prepared.register(true))
        {
            Ok(outcome) => {
                prepared.files.commit();
                Ok(outcome)
            }
            Err(error) => {
                log::error!("Install failed (rolling back): {error:#}");
                let rollback = prepared.rollback(prev);
                Err(InstallFailure { error, rollback })
            }
        }
    }

    /// Capture original command line, start type and whether it was running.
    /// Transitional states (StartPending/StopPending/Paused) still have readable
    /// config and must not block repair/reinstallation.
    pub fn capture_prev_service() -> PrevService {
        let Ok(manager) =
            ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        else {
            return PrevService::Unknown;
        };
        match manager.open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_CONFIG | ServiceAccess::QUERY_STATUS,
        ) {
            Ok(service) => match service.query_config() {
                Ok(cfg) => {
                    let Ok(status) = service.query_status() else {
                        return PrevService::Unknown;
                    };
                    let was_running = matches!(
                        status.current_state,
                        ServiceState::Running | ServiceState::StartPending
                    );
                    PrevService::Known {
                        command: cfg.executable_path,
                        start_type: cfg.start_type,
                        was_running,
                    }
                }
                Err(_) => PrevService::Unknown,
            },
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32) =>
            {
                PrevService::None
            }
            Err(_) => PrevService::Unknown,
        }
    }

    /// Restore the exact previous service command/start type and running state,
    /// or delete a newly created service.
    pub fn rollback_install(prev: &PrevService) -> RollbackOutcome {
        restore_service(prev, true)
    }

    fn restore_service(prev: &PrevService, restart: bool) -> RollbackOutcome {
        match prev {
            PrevService::Unknown => {
                log::warn!(
                    "Service existed but its path could not be read; registration left untouched"
                );
                match start_service() {
                    Ok(()) => RollbackOutcome::RestoredUnknown,
                    Err(e) => {
                        log::error!(
                            "Rollback left registration untouched but service start failed: {e:#}"
                        );
                        RollbackOutcome::Failed(format!(
                            "Service registration untouched, but failed to start service: {e:#}"
                        ))
                    }
                }
            }
            PrevService::None => match delete_service() {
                Ok(()) => RollbackOutcome::Restored,
                Err(e) => {
                    log::error!("Rollback delete_service failed: {e:#}");
                    RollbackOutcome::Failed(format!("{e:#}"))
                }
            },
            PrevService::Known {
                command,
                start_type,
                was_running,
            } => {
                match restore_previous_service(command, *start_type).and_then(|()| {
                    if *was_running && restart {
                        start_service()?;
                    }
                    if restart {
                        if let Err(e) = set_recovery_actions() {
                            log::warn!(
                                "Failed to re-arm service recovery actions (ignored): {e:#}"
                            );
                        }
                    }
                    Ok(())
                }) {
                    Ok(()) => RollbackOutcome::Restored,
                    Err(e) => RollbackOutcome::Failed(format!(
                        "Failed to restore previous service: {e:#}"
                    )),
                }
            }
        }
    }

    /// 控制台英文回滚行（CLI 与 silent 共用；None = 无需打印）。
    pub fn rollback_line_en(outcome: &RollbackOutcome) -> Option<String> {
        match outcome {
            RollbackOutcome::NotNeeded => None,
            RollbackOutcome::Restored => Some("Rolled back to the previous service.".to_string()),
            RollbackOutcome::RestoredUnknown => Some(
                "Service existed but its path was unreadable; registration untouched, service restarted."
                    .to_string(),
            ),
            // 回滚失败详情可能含中文（核心/GUI 文案）：英文标签 + 原文，不翻译。
            RollbackOutcome::Failed(r) => Some(format!("ROLLBACK FAILED: {r}")),
        }
    }

    /// 回家模式守卫（托盘启动时问一次）：服务被设成"按需/禁用"且没在跑。
    ///
    /// `None` = SCM 查询失败；调用方按"不退出"处理（宁可留着托盘，也别把
    /// 正常状态误判成回家模式）。
    pub fn home_mode_standby() -> Option<bool> {
        let mgr =
            ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
        let svc = mgr
            .open_service(
                SERVICE_NAME,
                ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG,
            )
            .ok()?;
        let status = svc.query_status().ok()?;
        let running = matches!(
            status.current_state,
            ServiceState::Running | ServiceState::StartPending
        );
        let start_type = svc.query_config().ok()?.start_type.to_raw();
        Some(crate::home_mode::tray_should_exit(start_type, running))
    }

    /// 服务是否已安装（三态：SCM 不可达/查询失败不再冒充"未安装"）。
    /// `service_exe: None` = 服务存在但配置读取失败、路径未知（存在但未知）。
    pub fn install_state() -> InstallState {
        let Ok(mgr) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        else {
            return InstallState::Unknown;
        };
        let access = ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG;
        match mgr.open_service(SERVICE_NAME, access) {
            Ok(svc) => match svc.query_config() {
                Ok(c) => {
                    let raw = c.executable_path.to_string_lossy();
                    let exe = crate::cmdline::first_token(&raw);
                    let service_exe = if exe.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(exe))
                    };
                    InstallState::Installed {
                        service_exe,
                        version: crate::shell::installed_version(),
                    }
                }
                Err(_) => InstallState::Installed {
                    service_exe: None,
                    version: crate::shell::installed_version(),
                },
            },
            // 仅"Service not found"是"未安装"；拒绝访问等真实错误是"未知"。
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32) =>
            {
                InstallState::NotInstalled
            }
            Err(_) => InstallState::Unknown,
        }
    }

    /// 配置 + 密文都在时返回学号（GUI 预填 / "使用现有密码"）。
    pub fn existing_account(cfg_path: &Path) -> Option<String> {
        let cfg = Config::load(cfg_path).ok()?;
        let id = cfg.account.student_id.trim().to_string();
        if id.is_empty() || cfg.account.password_blob.is_empty() {
            None
        } else {
            Some(id)
        }
    }

    /// uninstall 入口（`gdut-net uninstall [--purge]`）：管理员校验 + 旧版回显都在壳内。
    pub fn uninstall(cfg_path: &Path, purge: bool) -> Result<()> {
        require_admin()?;
        let report = uninstall_core(cfg_path, purge)?;
        match report.service {
            Step::Done => println!("Service removed"),
            Step::Skipped => println!("Service not found, skipping"),
            // service 失败走 Err（不会进报告）；此臂仅为穷尽匹配。
            Step::Failed(e) => eprintln!("Failed to remove service (ignored): {e}"),
        }
        match report.event_source {
            Step::Done => println!("Event source removed"),
            Step::Failed(e) => eprintln!("Failed to remove event source (ignored): {e}"),
            Step::Skipped => {}
        }
        match report.entropy {
            Step::Done => println!("Entropy removed"),
            Step::Failed(e) => eprintln!("Failed to remove entropy (ignored): {e}"),
            Step::Skipped => {}
        }
        match report.autostart {
            Step::Done => println!("Tray autostart removed"),
            Step::Failed(e) => eprintln!("Failed to remove tray autostart (ignored): {e}"),
            Step::Skipped => {}
        }
        if let Some(PurgeStep { dir, step }) = report.purge {
            match step {
                Step::Done => println!("Removed {}", dir.display()),
                Step::Skipped => println!("{} not found, skipping", dir.display()),
                // purge 失败走 Err（不会进报告）。
                Step::Failed(e) => eprintln!("Failed to remove {} (ignored): {e}", dir.display()),
            }
        }
        Ok(())
    }

    /// 卸载核心：每步幂等宽容、不打印；回显由调用方按 [`UninstallReport`] 渲染。
    pub fn uninstall_core(cfg_path: &Path, purge: bool) -> Result<UninstallReport> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed to connect to service manager (administrator required)")?;

        let service_access =
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
        let service = match manager.open_service(SERVICE_NAME, service_access) {
            Ok(service) => {
                stop_and_wait(&service, STOP_TIMEOUT)?;
                service.delete().context("Failed to delete service")?;
                Step::Done
            }
            // 仅"Service not found"属幂等场景；拒绝访问等真实错误照常上抛。
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32) =>
            {
                Step::Skipped
            }
            Err(e) => return Err(anyhow!("Failed to open service: {e}")),
        };

        let event_source = match eventlog::unregister_source() {
            Ok(()) => Step::Done,
            Err(e) => Step::Failed(e.to_string()),
        };
        let entropy = match crate::crypto::delete_entropy() {
            Ok(()) => Step::Done,
            Err(e) => Step::Failed(e.to_string()),
        };
        let autostart = match crate::tray::unregister_autostart() {
            Ok(()) => Step::Done,
            Err(e) => Step::Failed(e.to_string()),
        };
        crate::shell::remove_shell_integration();

        let purge = if purge {
            let dir = program_data_dir(cfg_path);
            ensure_purge_safe(&dir)?;
            let step = match std::fs::remove_dir_all(&dir) {
                Ok(()) => Step::Done,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Step::Skipped,
                Err(e) => return Err(anyhow!("Failed to remove {}: {e}", dir.display())),
            };
            Some(PurgeStep { dir, step })
        } else {
            None
        };

        Ok(UninstallReport {
            service,
            event_source,
            entropy,
            autostart,
            purge,
        })
    }

    /// 停止服务；未安装时 no-op。超时或权限异常报错。
    pub fn stop_service(timeout: Duration) -> Result<()> {
        let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed to connect to service manager")?;
        let svc = match mgr.open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP,
        ) {
            Ok(s) => s,
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32) =>
            {
                return Ok(());
            }
            Err(e) => return Err(anyhow!("Failed to open service to stop: {e}")),
        };
        stop_and_wait(&svc, timeout)
    }

    /// 启动服务；未安装时报错（setup / GUI 的"启动服务"按钮用）。
    pub fn start_service() -> Result<()> {
        let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed to connect to service manager")?;
        let svc = mgr
            .open_service(
                SERVICE_NAME,
                ServiceAccess::START | ServiceAccess::QUERY_STATUS,
            )
            .context("gdut-net service is not installed")?;
        let deadline = Instant::now() + Duration::from_secs(16);
        loop {
            match svc.query_status()?.current_state {
                ServiceState::Running => return Ok(()),
                ServiceState::StartPending => break,
                ServiceState::StopPending => {
                    if Instant::now() >= deadline {
                        bail!("Service did not finish stopping before start");
                    }
                    sleep(Duration::from_millis(250));
                }
                _ => {
                    svc.start(&Vec::<OsString>::new())?;
                    break;
                }
            }
        }
        // StartService returns before service_main loads the configuration.
        loop {
            let status = svc.query_status()?;
            match status.current_state {
                ServiceState::Running => return Ok(()),
                ServiceState::Stopped => bail!("Service startup failed: {:?}", status.exit_code),
                _ if Instant::now() >= deadline => bail!("Service startup timed out"),
                _ => sleep(Duration::from_millis(250)),
            }
        }
    }

    /// purge 防护：配置路径父目录可能被 --config 指到任意位置（极端：盘根），
    /// remove_dir_all 之前必须确认目录身份——目录名为 gdut-net（大小写不敏感），
    /// 否则拒绝删除。
    fn ensure_purge_safe(dir: &Path) -> Result<()> {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if name == "gdut-net" {
            return Ok(());
        }
        bail!(
            "Refusing to delete suspicious directory {} (not named gdut-net), please remove manually",
            dir.display()
        )
    }

    /// 服务运行入口（`gdut-net run`）：先分发器，成功即阻塞至服务停止。
    pub fn service_main() -> Result<()> {
        service_dispatcher::start(SERVICE_NAME, ffi_service_main)
            .context("Service dispatcher failed (must run as service)")
    }

    /// 服务真实主体：注册控制处理器 → Running → 跑运行时 → Stopped。
    /// 所有失败路径先经 stderr 兜底输出（logger 可能未装），再报 Stopped
    /// 后退出——绝不静默消失让 SCM 盲目重启。
    fn service_run(_arguments: Vec<OsString>) {
        let code = match run_service() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("gdut-net: service crashed: {e:#}");
                log::error!("Service crashed: {e:#}");
                // 非零码退出：让 SCM 的失败恢复动作（Restart 5s/30s/60s）接管。
                1
            }
        };
        // 无论成败都显式退出：曾观察到 SCM 已 Stopped 但进程残留（阻塞
        // 服务重建 1073），exit 兜底保证进程生命周期与 SCM 状态一致。
        std::process::exit(code);
    }

    fn run_service() -> Result<()> {
        let token = CancellationToken::new();
        let stop_token = token.clone();
        let status_handle =
            service_control_handler::register(SERVICE_NAME, move |event| match event {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    stop_token.cancel();
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            })?;

        status_handle.set_service_status(service_status(
            ServiceState::StartPending,
            0,
            Duration::from_secs(5),
            0,
        ))?;

        let cfg_path = std::env::args()
            .position(|a| a == "--config")
            .and_then(|i| std::env::args().nth(i + 1))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(crate::paths::CONFIG_PATH));
        let cfg = match Config::load(&cfg_path) {
            Ok(cfg) => cfg,
            Err(e) => {
                let ctx = anyhow::anyhow!(e)
                    .context(format!("Failed to load config: {}", cfg_path.display()));
                eprintln!("gdut-net: {ctx:#}");
                report_stopped(&status_handle, 1);
                return Err(ctx);
            }
        };

        let log_guard = match crate::logging::init_service_logging(&cfg.log) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("gdut-net: failed to init file logging: {e:#}");
                report_stopped(&status_handle, 1);
                return Err(e).context("Failed to init file logging");
            }
        };
        std::mem::forget(log_guard);
        let pass = match crate::crypto::unprotect(&cfg.account.password_blob) {
            Ok(p) => p,
            Err(e) => {
                let ctx = anyhow::anyhow!(e)
                    .context("Failed to decrypt password_blob (re-run install to enter password)");
                eprintln!("gdut-net: {ctx:#}");
                log::error!("{ctx:#}");
                report_stopped(&status_handle, 1);
                return Err(ctx);
            }
        };
        log::info!(
            "gdut-net service started (config: {}, log dir: {})",
            cfg_path.display(),
            cfg.log.dir
        );

        status_handle.set_service_status(service_status(
            ServiceState::Running,
            0,
            Duration::from_secs(0),
            0,
        ))?;

        let result = crate::runtime::start_all(cfg, cfg_path, pass, token);

        report_stopped(&status_handle, if result.is_ok() { 0 } else { 1 });
        result
    }

    /// 上报 Stopped（尽力而为：上报失败不影响原错误上抛；非零退出码触发 SCM 失败恢复）。
    fn report_stopped(status_handle: &ServiceStatusHandle, exit_code: u32) {
        if let Err(e) = status_handle.set_service_status(service_status(
            ServiceState::Stopped,
            0,
            Duration::from_secs(0),
            exit_code,
        )) {
            eprintln!("gdut-net: failed to report Stopped status: {e}");
        }
    }

    fn service_status(
        state: ServiceState,
        checkpoint: u32,
        wait_hint: Duration,
        exit_code: u32,
    ) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: match state {
                ServiceState::Running => {
                    ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
                }
                _ => ServiceControlAccept::empty(),
            },
            exit_code: windows_service::service::ServiceExitCode::Win32(exit_code),
            checkpoint,
            wait_hint,
            process_id: None,
        }
    }

    fn require_admin() -> Result<()> {
        if unsafe { IsUserAnAdmin() }.as_bool() {
            Ok(())
        } else {
            bail!("Administrator required: run PowerShell/cmd as administrator and retry")
        }
    }

    fn read_stdin_password() -> Result<String> {
        use std::io::BufRead;
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .context("Failed to read password from stdin")?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }

    fn prompt_nonempty(prompt: &str) -> Result<String> {
        loop {
            let s = rpassword::prompt_password(prompt)?;
            let s = s.trim().to_string();
            if !s.is_empty() {
                return Ok(s);
            }
            println!("Input must not be empty, try again");
        }
    }

    /// 创建/更新服务；返回 true = 服务已存在、配置被刷新（旧 CLI 行由壳回显，核心不打印）。
    fn create_service(cfg_path: &Path, service_exe: &Path) -> Result<bool> {
        let manager = ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .context("Failed to connect to service manager (administrator required)")?;

        let info = ServiceInfo {
            name: OsString::from(SERVICE_NAME),
            display_name: OsString::from("GDUT Wired Network Client"),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: service_exe.to_path_buf(),
            launch_arguments: vec![
                OsString::from("--config"),
                OsString::from(cfg_path.as_os_str()),
                OsString::from("run"),
            ],
            dependencies: vec![],
            account_name: None,
            account_password: None,
        };
        // 幂等：已存在（1073）不报错——先 stop 再 update_config 刷新二进制路径/参数，重装场景友好。
        let refreshed = match manager.create_service(&info, ServiceAccess::CHANGE_CONFIG) {
            Ok(_) => false,
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_EXISTS.0 as i32) =>
            {
                let existing = manager
                    .open_service(
                        SERVICE_NAME,
                        ServiceAccess::CHANGE_CONFIG
                            | ServiceAccess::QUERY_STATUS
                            | ServiceAccess::STOP,
                    )
                    .context("Service already exists, failed to open")?;
                let _ = stop_and_wait(&existing, STOP_TIMEOUT);
                existing
                    .change_config(&info)
                    .context("Service already exists, failed to update config")?;
                true
            }
            Err(e) => return Err(anyhow!("Failed to create service: {e}")),
        };
        Ok(refreshed)
    }

    /// Restore the exact original command line, including a custom config
    /// argument, and its start type. Home mode stays disabled/stopped.
    fn restore_previous_service(command: &Path, start_type: ServiceStartType) -> Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::System::Services::{
            ChangeServiceConfigW, ENUM_SERVICE_TYPE, SC_HANDLE, SERVICE_ERROR, SERVICE_NO_CHANGE,
            SERVICE_START_TYPE,
        };
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
        let service = manager.open_service(SERVICE_NAME, ServiceAccess::CHANGE_CONFIG)?;
        let command: Vec<u16> = command.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            ChangeServiceConfigW(
                SC_HANDLE(service.raw_handle()),
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_START_TYPE(start_type.to_raw()),
                SERVICE_ERROR(SERVICE_NO_CHANGE),
                PCWSTR(command.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        }?;
        Ok(())
    }

    /// 回滚新建失败的服务：删除（不存在视为成功）。
    pub fn delete_service() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
        match manager.open_service(SERVICE_NAME, ServiceAccess::DELETE) {
            Ok(svc) => svc.delete().context("Failed to delete service"),
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32) =>
            {
                Ok(())
            }
            Err(error) => Err(error).context("Failed to open service for rollback deletion"),
        }
    }

    /// 3 段失败恢复：Restart 5s/30s/60s，失败计数 24h 后清零。
    /// windows-service 0.8 已封装 ChangeServiceConfig2W（update_failure_actions）。
    pub(crate) fn set_recovery_actions() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed to connect to service manager")?;
        // Windows requires SERVICE_START alongside SERVICE_CHANGE_CONFIG for SC_ACTION_RESTART.
        let service = manager
            .open_service(
                SERVICE_NAME,
                ServiceAccess::CHANGE_CONFIG | ServiceAccess::START,
            )
            .context("Failed to open service for CHANGE_CONFIG|START")?;
        service
            .update_failure_actions(ServiceFailureActions {
                reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(
                    RESET_PERIOD_SECS,
                )),
                reboot_msg: None,
                command: None,
                actions: Some(vec![
                    ServiceAction {
                        action_type: ServiceActionType::Restart,
                        delay: Duration::from_secs(5),
                    },
                    ServiceAction {
                        action_type: ServiceActionType::Restart,
                        delay: Duration::from_secs(30),
                    },
                    ServiceAction {
                        action_type: ServiceActionType::Restart,
                        delay: Duration::from_secs(60),
                    },
                ]),
            })
            .context("Failed to update service failure actions")?;
        service
            .set_failure_actions_on_non_crash_failures(true)
            .context("Failed to enable failure actions on non-crash failures")?;
        Ok(())
    }

    pub(crate) fn clear_recovery_actions() -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Failed to connect to service manager")?;
        let service = manager
            .open_service(SERVICE_NAME, ServiceAccess::CHANGE_CONFIG)
            .context("Failed to open service for CHANGE_CONFIG")?;
        service
            .update_failure_actions(ServiceFailureActions {
                reset_period: ServiceFailureResetPeriod::Never,
                reboot_msg: None,
                command: None,
                actions: Some(Vec::new()),
            })
            .context("Failed to clear service failure actions")?;
        service
            .set_failure_actions_on_non_crash_failures(false)
            .context("Failed to disable failure actions on non-crash failures")?;
        Ok(())
    }

    fn stop_and_wait(service: &windows_service::service::Service, timeout: Duration) -> Result<()> {
        if service.query_status()?.current_state == ServiceState::Stopped {
            return Ok(());
        }
        if let Err(e) = service.stop() {
            log::warn!("Service stop request failed (polling status): {e}");
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if service.query_status()?.current_state == ServiceState::Stopped {
                return Ok(());
            }
            sleep(Duration::from_millis(250));
        }
        bail!("Service did not stop within {timeout:?}")
    }

    /// ProgramData 根：配置路径的上级目录（缺省 `crate::paths::DATA_DIR`）。
    fn program_data_dir(cfg_path: &Path) -> PathBuf {
        cfg_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from(crate::paths::DATA_DIR))
    }

    #[cfg(test)]
    #[test]
    fn incompatible_config_fails_before_publishing_or_touching_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let mut cfg: Config = toml::from_str(&Config::sample()).unwrap();
        cfg.heartbeat.enabled = true;
        cfg.heartbeat.interval_secs = 4;
        cfg.save(&cfg_path).unwrap();
        let original = std::fs::read(&cfg_path).unwrap();
        let req = InstallRequest {
            cfg_path: cfg_path.clone(),
            student_id: None,
            credential: Credential::KeepExisting,
            service_exe: dir.path().join("gdut-net.exe"),
            tray_exe: dir.path().join("gdut-net.exe"),
        };
        let error = prepare_install(req, &PrevService::None).err().unwrap();
        assert!(error.to_string().contains("heartbeat.interval_secs"));
        assert_eq!(std::fs::read(cfg_path).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[cfg(windows)]
pub use win::{
    capture_prev_service, delete_service, existing_account, home_mode_standby, install,
    install_core, install_state, install_with_rollback, rollback_install, rollback_line_en,
    service_main, start_service, stop_service, uninstall, uninstall_core, Credential,
    InstallFailure, InstallOutcome, InstallRequest, InstallState, PrevService, PurgeStep,
    RollbackOutcome, Step, UninstallReport, STEP_UNINSTALL_AUTOSTART, STEP_UNINSTALL_ENTROPY,
    STEP_UNINSTALL_EVENT_SOURCE, STEP_UNINSTALL_SERVICE,
};
#[cfg(windows)]
pub(crate) use win::{prepare_install, set_recovery_actions};

#[cfg(windows)]
pub const SERVICE_NAME: &str = "gdut-net";
