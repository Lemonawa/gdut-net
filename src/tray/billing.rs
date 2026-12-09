//! 校园网账务运行在独立的 WebView2 私密会话里。官方页面处理表单与验证码。

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine as _;
use eframe::egui;
use serde::{Deserialize, Serialize};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2Environment10, ICoreWebView2EnvironmentOptions, ICoreWebView2Settings4,
    COREWEBVIEW2_WEB_ERROR_STATUS, COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
};
use webview2_com::{
    take_pwstr, CallDevToolsProtocolMethodCompletedHandler,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    ExecuteScriptCompletedHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows_webview::core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR};
use windows_webview::Win32::Foundation::{HWND, RECT};
use windows_webview::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_webview::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetClientRect, WS_POPUP,
};

const ORIGIN: &str = "https://selfmanager.gdut.edu.cn";
const DASHBOARD: &str = "https://selfmanager.gdut.edu.cn/dashboard";
const QUERY_TIMEOUT: Duration = Duration::from_secs(20);
const TRAFFIC_TIMEOUT: Duration = Duration::from_secs(14);
const FORM_PROBE_INTERVAL: Duration = Duration::from_millis(200);
const IDLE_WAIT: Duration = Duration::from_millis(u32::MAX as u64 - 1);

#[derive(Deserialize)]
pub(super) struct Details {
    pub balance: Option<String>,
    pub expires: Option<String>,
    pub months: Option<u32>,
    #[serde(skip)]
    pub traffic: Option<Traffic>,
}

#[derive(Deserialize)]
pub(super) struct Traffic {
    pub start_date: String,
    pub end_date: String,
    pub total_mb: Option<f64>,
    pub upload_mb: Option<f64>,
    pub download_mb: Option<f64>,
}

#[derive(Default)]
pub(super) enum State {
    #[default]
    Idle,
    Loading,
    Challenge(Challenge),
    Ready,
    Rejected,
    AccountUnavailable,
    Failed,
    Unavailable,
}

pub(super) struct Challenge {
    pub image: egui::TextureHandle,
    pub answer: String,
    pub retry: bool,
}

#[derive(Default)]
pub(super) struct Billing {
    session: Option<Session>,
    pub state: State,
    pub details: Option<Details>,
}

impl Billing {
    pub fn check(&mut self, ctx: &egui::Context) {
        self.send(ctx, Action::Check);
    }

    pub fn submit_challenge(&mut self, ctx: &egui::Context) {
        if let State::Challenge(challenge) = &self.state {
            let code = challenge.answer.trim();
            if !code.is_empty() {
                self.send(ctx, Action::Submit(code.to_owned()));
            }
        }
    }

    /// 关闭隐藏的 WebView2 进程释放内存，保留已查到的账务快照。
    pub fn release_browser(&mut self) {
        self.session = None;
        if matches!(self.state, State::Loading | State::Challenge(_)) {
            self.state = if self.details.is_some() {
                State::Ready
            } else {
                State::Idle
            };
        }
    }

    fn send(&mut self, ctx: &egui::Context, action: Action) {
        if let Some(session) = &self.session {
            if session.send(action.clone()) {
                self.state = State::Loading;
                return;
            }
            // 工作线程已退出，丢弃旧会话后尝试重建一次。
            self.session = None;
        }
        self.session = Session::start(ctx.clone()).ok();
        self.state = match &self.session {
            Some(session) if session.send(action) => State::Loading,
            _ => {
                self.session = None;
                State::Unavailable
            }
        };
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        let Some(session) = &self.session else { return };
        for update in session.updates.try_iter() {
            self.state = match update {
                Update::Challenge { image, retry } => {
                    self.details = None;
                    State::Challenge(Challenge {
                        image: ctx.load_texture(
                            "billing_captcha",
                            image,
                            egui::TextureOptions::LINEAR,
                        ),
                        answer: String::new(),
                        retry,
                    })
                }
                Update::Details(details) => {
                    self.details = Some(details);
                    State::Ready
                }
                Update::Rejected => {
                    self.details = None;
                    State::Rejected
                }
                Update::AccountUnavailable => State::AccountUnavailable,
                Update::Failed => State::Failed,
                Update::Unavailable => State::Unavailable,
            };
        }
        if matches!(self.state, State::Unavailable) {
            self.session = None;
        }
    }
}

#[derive(Clone)]
enum Action {
    Check,
    Submit(String),
    Stop,
}

enum Update {
    Challenge {
        image: egui::ColorImage,
        retry: bool,
    },
    Details(Details),
    Rejected,
    AccountUnavailable,
    Failed,
    Unavailable,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LoginForm {
    Automatic,
    Pending,
    Challenge {
        width: usize,
        height: usize,
        rgba: String,
    },
}

enum Page {
    Login(u64),
    Form(u64, LoginForm),
    Details(u64, Details),
    Traffic {
        request_id: u64,
        data: Option<Traffic>,
    },
    Failed(u64),
}

impl Page {
    fn request_id(&self) -> u64 {
        match self {
            Page::Login(id)
            | Page::Form(id, _)
            | Page::Details(id, _)
            | Page::Traffic { request_id: id, .. }
            | Page::Failed(id) => *id,
        }
    }
}

#[derive(Serialize)]
struct Credentials<'a> {
    student_id: &'a str,
    password: &'a str,
    code: &'a str,
}

struct Session {
    actions: mpsc::Sender<Action>,
    wake: Arc<OwnedHandle>,
    updates: mpsc::Receiver<Update>,
}

impl Session {
    fn start(ctx: egui::Context) -> Result<Self> {
        let event = unsafe { CreateEventW(None, false, false, None) }?;
        let wake = Arc::new(unsafe { OwnedHandle::from_raw_handle(event.0) });
        let worker_wake = Arc::clone(&wake);
        let (actions, action_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        std::thread::Builder::new()
            .name("gdut-net-billing".into())
            .spawn(move || {
                let publish = |update| {
                    let _ = update_tx.send(update);
                    ctx.request_repaint();
                };
                if let Err(error) = run(&worker_wake, &action_rx, &publish) {
                    log::warn!("Billing browser unavailable: {error:#}");
                    publish(Update::Unavailable);
                }
            })?;
        Ok(Self {
            actions,
            wake,
            updates,
        })
    }

    fn send(&self, action: Action) -> bool {
        self.actions.send(action).is_ok()
            && unsafe { SetEvent(HANDLE(self.wake.as_raw_handle())) }.is_ok()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.send(Action::Stop);
    }
}

fn run(
    wake: &OwnedHandle,
    actions: &mpsc::Receiver<Action>,
    publish: &impl Fn(Update),
) -> Result<()> {
    let _apartment = Apartment::enter()?;
    let window = BrowserHost::new()?;
    let browser = Browser::new(window.0)?;
    let (pages_tx, pages) = mpsc::channel();
    let active_id = Arc::new(AtomicU64::new(0));
    browser.watch_pages(pages_tx.clone(), Arc::clone(&active_id))?;

    let mut request = None;
    let mut request_id = 0_u64;
    loop {
        // 队列中若积压多条操作，Stop 优先，否则只执行最新一条，避免并发导航串台。
        let mut latest_action = None;
        for action in actions.try_iter() {
            if matches!(action, Action::Stop) {
                return Ok(());
            }
            latest_action = Some(action);
        }
        if let Some(action) = latest_action {
            request_id += 1;
            active_id.store(request_id, Ordering::Release);
            let mut next = Request::new(request_id);
            let failed = match action {
                Action::Stop => return Ok(()),
                Action::Check => {
                    let _ = unsafe { browser.view.Stop() };
                    unsafe { browser.view.Navigate(&HSTRING::from(DASHBOARD)) }
                        .is_err()
                        .then_some(Update::Failed)
                }
                Action::Submit(code) => next.submit(&browser, &code, pages_tx.clone()),
            };
            request = finish_or_wait(next, failed, publish);
        }
        for page in pages.try_iter() {
            let Some(mut active) = request.take() else {
                continue;
            };
            if page.request_id() != active.id {
                request = Some(active);
                continue;
            }
            let result = match page {
                Page::Login(id) => browser
                    .probe_form(id, pages_tx.clone())
                    .is_err()
                    .then_some(Update::Failed),
                Page::Form(_, LoginForm::Automatic) if active.submitted => Some(Update::Rejected),
                Page::Form(_, LoginForm::Automatic) => {
                    active.submit(&browser, "", pages_tx.clone())
                }
                Page::Form(_, LoginForm::Pending) => {
                    active.probe_at = Some(Instant::now() + FORM_PROBE_INTERVAL);
                    None
                }
                Page::Form(
                    _,
                    LoginForm::Challenge {
                        width,
                        height,
                        rgba,
                    },
                ) => Some(
                    captcha_image(width, height, &rgba).map_or(Update::Failed, |image| {
                        Update::Challenge {
                            image,
                            retry: active.submitted,
                        }
                    }),
                ),
                Page::Details(_, details) => {
                    active.details = Some(details);
                    active.deadline = Instant::now() + TRAFFIC_TIMEOUT;
                    active.probe_at = None;
                    if browser.query_traffic(active.id, pages_tx.clone()).is_err() {
                        Some(active.finish(None))
                    } else {
                        None
                    }
                }
                Page::Traffic { data, .. } => Some(active.finish(data)),
                Page::Failed(_) => Some(active.finish(None)),
            };
            request = finish_or_wait(active, result, publish);
        }

        let mut wait = IDLE_WAIT;
        if let Some(mut active) = request.take() {
            let now = Instant::now();
            let result = if active.deadline <= now {
                let _ = unsafe { browser.view.Stop() };
                Some(active.finish(None))
            } else if active.probe_at.is_some_and(|probe| probe <= now) {
                active.probe_at = None;
                browser
                    .probe_form(active.id, pages_tx.clone())
                    .is_err()
                    .then_some(Update::Failed)
            } else {
                None
            };
            request = finish_or_wait(active, result, publish);
            if let Some(active) = &request {
                wait = active
                    .probe_at
                    .unwrap_or(active.deadline)
                    .min(active.deadline)
                    .saturating_duration_since(Instant::now());
            }
        }
        // 浏览器宿主始终隐藏，等页面回调、托盘操作或查询截止。
        super::pump_once(Some(wait), Some(&HANDLE(wake.as_raw_handle())))?;
    }
}

struct Request {
    id: u64,
    deadline: Instant,
    probe_at: Option<Instant>,
    submitted: bool,
    details: Option<Details>,
}

impl Request {
    fn new(id: u64) -> Self {
        Self {
            id,
            deadline: Instant::now() + QUERY_TIMEOUT,
            probe_at: None,
            submitted: false,
            details: None,
        }
    }

    fn finish(&mut self, traffic: Option<Traffic>) -> Update {
        if let Some(mut details) = self.details.take() {
            details.traffic = traffic;
            Update::Details(details)
        } else {
            Update::Failed
        }
    }

    fn submit(
        &mut self,
        browser: &Browser,
        code: &str,
        pages: mpsc::Sender<Page>,
    ) -> Option<Update> {
        self.submitted = true;
        let Ok(config) = crate::config::Config::load(Path::new(crate::paths::CONFIG_PATH)) else {
            return Some(Update::AccountUnavailable);
        };
        let account = config.account;
        let Ok(password) = crate::crypto::unprotect(&account.password_blob) else {
            return Some(Update::AccountUnavailable);
        };
        if account.student_id.trim().is_empty() || password.trim().is_empty() {
            return Some(Update::AccountUnavailable);
        }
        browser
            .submit(
                self.id,
                &Credentials {
                    student_id: &account.student_id,
                    password: &password,
                    code,
                },
                pages,
            )
            .is_err()
            .then_some(Update::Failed)
    }
}

fn finish_or_wait(
    request: Request,
    result: Option<Update>,
    publish: &impl Fn(Update),
) -> Option<Request> {
    match result {
        Some(result) => {
            publish(result);
            None
        }
        None => Some(request),
    }
}

fn captcha_image(width: usize, height: usize, rgba: &str) -> Option<egui::ColorImage> {
    if !(1..=512).contains(&width) || !(1..=128).contains(&height) {
        return None;
    }
    let size = width * height * 4;
    if rgba.len() != size.div_ceil(3) * 4 {
        return None;
    }
    let pixels = base64::engine::general_purpose::STANDARD
        .decode(rgba)
        .ok()?;
    (pixels.len() == size)
        .then(|| egui::ColorImage::from_rgba_unmultiplied([width, height], &pixels))
}

fn portal_path(url: &str) -> Option<&str> {
    let rest = url.strip_prefix(ORIGIN)?;
    let path = rest.split(['?', '#', ';']).next()?;
    (path.is_empty() || path.starts_with('/')).then_some(path)
}

struct Browser {
    controller: ICoreWebView2Controller,
    view: ICoreWebView2,
}

impl Browser {
    fn new(window: HWND) -> Result<Self> {
        let data_dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .context("Local application data directory is unavailable")?
            .join("gdut-net-billing");
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                CreateCoreWebView2EnvironmentWithOptions(
                    PCWSTR::null(),
                    &HSTRING::from(data_dir.as_os_str()),
                    None::<&ICoreWebView2EnvironmentOptions>,
                    &handler,
                )?;
                Ok(())
            }),
            Box::new(move |result, environment| {
                result?;
                let _ = tx.send(environment);
                Ok(())
            }),
        )?;
        let environment: ICoreWebView2Environment10 = rx
            .recv_timeout(QUERY_TIMEOUT)
            .context("Timed out waiting for WebView2 environment")?
            .context("Missing WebView2 environment")?
            .cast()?;
        let options = unsafe { environment.CreateCoreWebView2ControllerOptions() }?;
        unsafe { options.SetIsInPrivateModeEnabled(true) }?;

        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                environment.CreateCoreWebView2ControllerWithOptions(window, &options, &handler)?;
                Ok(())
            }),
            Box::new(move |result, controller| {
                result?;
                let _ = tx.send(controller);
                Ok(())
            }),
        )?;
        let controller = rx
            .recv_timeout(QUERY_TIMEOUT)
            .context("Timed out waiting for WebView2 controller")?
            .context("Missing WebView2 controller")?;
        let view = unsafe { controller.CoreWebView2() }?;
        let browser = Self { controller, view };
        unsafe {
            let settings = browser.view.Settings()?;
            settings.SetAreDevToolsEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetIsWebMessageEnabled(false)?;
            settings.SetAreDefaultScriptDialogsEnabled(false)?;
            let profile = settings.cast::<ICoreWebView2Settings4>()?;
            profile.SetIsPasswordAutosaveEnabled(false)?;
            profile.SetIsGeneralAutofillEnabled(false)?;
            let mut bounds = RECT::default();
            GetClientRect(window, &mut bounds)?;
            browser.controller.SetBounds(bounds)?;
            browser.controller.SetIsVisible(true)?;
        }
        Ok(browser)
    }

    fn watch_pages(&self, pages: mpsc::Sender<Page>, active_id: Arc<AtomicU64>) -> Result<()> {
        let mut token = 0;
        unsafe {
            self.view.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        args.SetCancel(portal_path(&take_pwstr(uri)).is_none())?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            self.view.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        args.SetHandled(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            self.view.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |view, args| {
                    if let (Some(view), Some(args)) = (view, args) {
                        let request_id = active_id.load(Ordering::Acquire);
                        let mut success = BOOL::default();
                        args.IsSuccess(&mut success)?;
                        if success.as_bool() {
                            if inspect_page(&view, request_id, &pages).is_err() {
                                let _ = pages.send(Page::Failed(request_id));
                            }
                        } else {
                            let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                            args.WebErrorStatus(&mut status)?;
                            if status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                                let _ = pages.send(Page::Failed(request_id));
                            }
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
        Ok(())
    }

    fn probe_form(
        &self,
        request_id: u64,
        pages: mpsc::Sender<Page>,
    ) -> windows_webview::core::Result<()> {
        let js = concat!(include_str!("billing_login.js"), "(null)");
        execute_script(&self.view, js, move |response| {
            let page = response
                .and_then(|text| serde_json::from_str(text).ok())
                .map_or(Page::Failed(request_id), |form| {
                    Page::Form(request_id, form)
                });
            let _ = pages.send(page);
        })
    }

    fn submit(
        &self,
        request_id: u64,
        credentials: &Credentials<'_>,
        pages: mpsc::Sender<Page>,
    ) -> Result<()> {
        // JSON 序列化处理引号和转义；脚本校验官方 HTTPS 表单后才写入并正常提交。
        // 参数只留在本次调用里，不进入 URL、日志、缓存或浏览器配置。
        let args = serde_json::to_string(credentials)?;
        let script = format!("{}({args})", include_str!("billing_login.js"));
        execute_script(&self.view, &script, move |response| {
            if response != Some("true") {
                let _ = pages.send(Page::Failed(request_id));
            }
        })?;
        Ok(())
    }

    fn query_traffic(&self, request_id: u64, pages: mpsc::Sender<Page>) -> Result<()> {
        // 等待 fetch 的 Promise，只把汇总后的计量结果传回托盘。
        let parameters = serde_json::json!({
            "expression": include_str!("billing_traffic.js"),
            "awaitPromise": true,
            "returnByValue": true,
        });
        let handler =
            CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |result, json| {
                let data = result.ok().and_then(|()| {
                    let mut response: serde_json::Value = serde_json::from_str(&json).ok()?;
                    serde_json::from_value(response.pointer_mut("/result/value")?.take()).ok()
                });
                let _ = pages.send(Page::Traffic { request_id, data });
                Ok(())
            }));
        unsafe {
            self.view.CallDevToolsProtocolMethod(
                w!("Runtime.evaluate"),
                &HSTRING::from(parameters.to_string()),
                &handler,
            )
        }?;
        Ok(())
    }
}

fn inspect_page(
    view: &ICoreWebView2,
    request_id: u64,
    pages: &mpsc::Sender<Page>,
) -> windows_webview::core::Result<()> {
    let mut uri = PWSTR::null();
    unsafe { view.Source(&mut uri) }?;
    match portal_path(&take_pwstr(uri)) {
        Some("/dashboard" | "/dashboard/") => {
            let pages = pages.clone();
            execute_script(view, include_str!("billing.js"), move |response| {
                let parsed = response.and_then(|text| serde_json::from_str::<Details>(text).ok());
                let update = match parsed {
                    Some(data)
                        if data.balance.is_some()
                            || data.expires.is_some()
                            || data.months.is_some() =>
                    {
                        Page::Details(request_id, data)
                    }
                    _ => Page::Failed(request_id),
                };
                let _ = pages.send(update);
            })?;
        }
        Some(path) if path.starts_with("/login") => {
            let _ = pages.send(Page::Login(request_id));
        }
        _ => {}
    }
    Ok(())
}

fn execute_script(
    view: &ICoreWebView2,
    script: &str,
    callback: impl FnOnce(Option<&str>) + 'static,
) -> windows_webview::core::Result<()> {
    let handler = ExecuteScriptCompletedHandler::create(Box::new(move |result, json| {
        callback(result.is_ok().then_some(json.as_str()));
        Ok(())
    }));
    unsafe { view.ExecuteScript(&HSTRING::from(script), &handler) }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = unsafe { self.controller.Close() };
    }
}

struct Apartment;

impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct BrowserHost(HWND);

impl BrowserHost {
    fn new() -> Result<Self> {
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                800,
                600,
                None,
                None,
                None,
                None,
            )
        }?;
        Ok(Self(hwnd))
    }
}

impl Drop for BrowserHost {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::portal_path;

    #[test]
    fn navigation_stays_on_the_official_login_and_dashboard() {
        assert_eq!(
            portal_path("https://selfmanager.gdut.edu.cn/dashboard"),
            Some("/dashboard")
        );
        assert_eq!(
            portal_path("https://selfmanager.gdut.edu.cn/login/verify;jsessionid=example?302=LI"),
            Some("/login/verify")
        );
        for unrelated in [
            "http://selfmanager.gdut.edu.cn/dashboard",
            "https://selfmanager.gdut.edu.cn.example.com/dashboard",
            "https://selfmanager.gdut.edu.cn@other.example/dashboard",
        ] {
            assert_eq!(portal_path(unrelated), None);
        }
    }
}
