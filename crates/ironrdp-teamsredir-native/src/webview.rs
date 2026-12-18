//! A WebView2 host for the call remoting page of `com.microsoft.rdc.dvc.wvr.1`.
//!
//! [`WebView2Host`] creates a hidden window with a WebView2 on its own single-threaded apartment thread when the
//! channel opens, loads the allow-listed page the session names, and relays messages between the page and the
//! session.
//! The page asks for the camera and microphone; the host grants them only to allow-listed pages, as Windows App does.

use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;

use ironrdp_dvc::{DvcChannelListener, DvcClientProcessor};
use ironrdp_teamsredir::webview::{
    CHANNEL_NAME, CLOSING_MESSAGE, ClientMessage, InitMessage, WebViewClient, WebViewHandler, is_allowed_url,
    is_page_log,
};
use tracing::{debug, info, trace, warn};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_CAMERA, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
    COREWEBVIEW2_PERMISSION_STATE_ALLOW, COREWEBVIEW2_PERMISSION_STATE_DENY, CreateCoreWebView2EnvironmentWithOptions,
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    CoTaskMemPWSTR, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, PermissionRequestedEventHandler, WebMessageReceivedEventHandler,
};
use windows::Win32::Foundation::{E_FAIL, E_POINTER, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer, MSG,
    PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RegisterClassW, SetTimer, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows_core::{PCWSTR, PWSTR, w};

use crate::{ChannelOutput, ChannelSender};

/// Browser arguments Windows App passes, so that the call's audio plays without a user gesture in the hidden view.
const BROWSER_ARGUMENTS: &str = "--autoplay-policy=no-user-gesture-required";

/// How long the page gets to end its call after [`CLOSING_MESSAGE`] before the view is destroyed.
const CLOSING_DELAY_MS: u32 = 2000;

/// Size of the hidden view; the page draws nothing the user sees.
const VIEW_WIDTH: i32 = 1280;
const VIEW_HEIGHT: i32 = 720;

/// Settings of the WebView2 host.
#[derive(Debug, Clone, Default)]
pub struct WebViewOptions {
    /// The connection's activity GUID, reported to the session as `rdpActivityId` in lowercase without braces.
    pub activity_id: Option<String>,
    /// WebView2 user data folder; by default `%LOCALAPPDATA%\IronRDP\TeamsWebView`.
    pub user_data_folder: Option<PathBuf>,
    /// Enables the developer tools of the hidden view.
    pub dev_tools: bool,
}

enum Command {
    /// Load the URL; `before_view` when the view did not exist yet when the session named it.
    Navigate {
        url: String,
        before_view: bool,
    },
    Post(String),
    Close,
}

/// [`WebViewHandler`] hosting the page in a hidden WebView2.
pub struct WebView2Host {
    output: ChannelOutput,
    options: Arc<WebViewOptions>,
    view: Option<ViewThread>,
    /// Set by the view thread when it loaded, once the view existed, a URL named before; see
    /// [`WebViewHandler::take_loaded_on_creation`].
    loaded_on_creation: Arc<AtomicBool>,
}

struct ViewThread {
    commands: mpsc::Sender<Command>,
    /// ID of the view thread, zero until its message queue exists.
    thread_id: Arc<AtomicU32>,
    /// The view exists, or its creation failed.
    created: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ViewThread {
    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            debug!("The WebView thread has stopped");
            return;
        }
        let thread_id = self.thread_id.load(Ordering::Acquire);
        if thread_id != 0 {
            // SAFETY: posting a message without pointers to a thread is always sound; failure means the thread is gone.
            let _ = unsafe { PostThreadMessageW(thread_id, WM_APP, WPARAM(0), LPARAM(0)) };
        }
        // Otherwise the thread drains the queue once it starts its message loop.
    }
}

impl core::fmt::Debug for WebView2Host {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebView2Host")
            .field("output", &self.output)
            .field("running", &self.view.is_some())
            .finish_non_exhaustive()
    }
}

impl WebView2Host {
    pub(crate) fn new(output: ChannelOutput, options: Arc<WebViewOptions>) -> Self {
        Self {
            output,
            options,
            view: None,
            loaded_on_creation: Arc::new(AtomicBool::new(false)),
        }
    }

    fn stop(&mut self) {
        if let Some(mut view) = self.view.take() {
            view.send(Command::Close);
            // The thread ends on its own after the closing delay; it is not joined, so the session loop never waits.
            drop(view.thread.take());
        }
    }
}

impl WebViewHandler for WebView2Host {
    fn channel_opened(&mut self) {
        self.stop();
        // A new view thread replaces the stopped one, which no longer reports anything.
        self.loaded_on_creation = Arc::new(AtomicBool::new(false));
        let (commands, queue) = mpsc::channel();
        let thread_id = Arc::new(AtomicU32::new(0));
        let created = Arc::new(AtomicBool::new(false));
        let view = ViewState {
            thread_id: Arc::clone(&thread_id),
            created: Arc::clone(&created),
            loaded_on_creation: Arc::clone(&self.loaded_on_creation),
        };
        let output = self.output.clone();
        let options = Arc::clone(&self.options);
        let thread = std::thread::Builder::new()
            .name("teams-webview".to_owned())
            .spawn(move || run_view_thread(&output, &options, &queue, &view));
        match thread {
            Ok(thread) => {
                self.view = Some(ViewThread {
                    commands,
                    thread_id,
                    created,
                    thread: Some(thread),
                });
            }
            Err(error) => warn!(%error, "Unable to start the WebView thread"),
        }
    }

    fn navigate(&mut self, url: &str) {
        match &self.view {
            Some(view) => view.send(Command::Navigate {
                url: url.to_owned(),
                before_view: !view.created.load(Ordering::Acquire),
            }),
            None => send_init(&self.output, &self.options, E_FAIL.0),
        }
    }

    /// UNTESTED: a URL named while the view is being created is loaded by the view thread once the view exists, which
    /// reports it here; no test runs WebView2.
    fn take_loaded_on_creation(&mut self) -> bool {
        self.loaded_on_creation.swap(false, Ordering::AcqRel)
    }

    fn post_to_page(&mut self, message: &str) {
        if let Some(view) = &self.view {
            view.send(Command::Post(message.to_owned()));
        }
    }

    fn channel_closed(&mut self) {
        self.stop();
    }
}

impl Drop for WebView2Host {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Creates a [`WebViewClient`] backed by [`WebView2Host`] for every channel the session opens.
pub struct WebViewListener {
    sender: ChannelSender,
    options: Arc<WebViewOptions>,
}

impl WebViewListener {
    pub fn new(sender: ChannelSender, options: WebViewOptions) -> Self {
        Self {
            sender,
            options: Arc::new(options),
        }
    }
}

impl core::fmt::Debug for WebViewListener {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebViewListener")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl DvcChannelListener for WebViewListener {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn create(&mut self, channel_id: u32) -> Option<Box<dyn DvcClientProcessor>> {
        let output = ChannelOutput::new(channel_id, Arc::clone(&self.sender));
        let host = WebView2Host::new(output.clone(), Arc::clone(&self.options));
        Some(output.bind(Box::new(WebViewClient::new(Box::new(host)))))
    }
}

fn send_init(output: &ChannelOutput, options: &WebViewOptions, status: i32) {
    let rdp_activity_id = options
        .activity_id
        .as_ref()
        .map(|id| id.trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase());
    output.send(
        ClientMessage::Init(InitMessage {
            status,
            rdp_activity_id,
        })
        .into_dvc_message(),
    );
}

/// The view and the window that holds it, owned by the view thread.
struct View {
    window: HWND,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: the controller belongs to this thread, which is the only one that touches it.
        let _ = unsafe { self.controller.Close() };
        // SAFETY: the window belongs to this thread and outlived the controller it held.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

/// What the view thread shares with its [`WebView2Host`].
struct ViewState {
    thread_id: Arc<AtomicU32>,
    created: Arc<AtomicBool>,
    loaded_on_creation: Arc<AtomicBool>,
}

fn run_view_thread(
    output: &ChannelOutput,
    options: &WebViewOptions,
    queue: &mpsc::Receiver<Command>,
    state: &ViewState,
) {
    // SAFETY: called once at the start of a new thread, balanced by `CoUninitialize` below.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if com.is_err() {
        warn!(
            hr = com.0,
            "Unable to enter a single-threaded apartment for the WebView"
        );
    }

    // Creates the thread's message queue before announcing its ID, so that no wake-up is lost.
    let mut message = MSG::default();
    // SAFETY: `message` is a valid out pointer.
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: no preconditions.
    state
        .thread_id
        .store(unsafe { GetCurrentThreadId() }, Ordering::Release);

    let (view, creation_status) = match create_view(output, options) {
        Ok(view) => {
            info!("Created the Teams call remoting WebView");
            (Some(view), 0)
        }
        Err(error) => {
            warn!(%error, "Unable to create the Teams call remoting WebView; is the WebView2 runtime installed?");
            let status = match &error {
                webview2_com::Error::WindowsError(error) => error.code().0,
                _ => E_FAIL.0,
            };
            (None, status)
        }
    };
    state.created.store(true, Ordering::Release);

    let mut closing_timer = None;
    'pump: loop {
        while let Ok(command) = queue.try_recv() {
            match (command, &view) {
                (Command::Navigate { url, before_view }, Some(view)) => match navigate(&view.webview, &url) {
                    Ok(()) if before_view => state.loaded_on_creation.store(true, Ordering::Release),
                    Ok(()) => {}
                    Err(error) => {
                        warn!(%error, "Unable to load the call remoting page");
                        send_init(output, options, error.code().0);
                    }
                },
                (Command::Navigate { .. }, None) => send_init(output, options, creation_status),
                (Command::Post(text), Some(view)) => post(&view.webview, &text),
                (Command::Post(_), None) => trace!("Dropping a page message: there is no WebView"),
                (Command::Close, Some(view)) if closing_timer.is_none() => {
                    post(&view.webview, CLOSING_MESSAGE);
                    // SAFETY: a thread timer without a callback; its WM_TIMER arrives in this loop.
                    closing_timer = Some(unsafe { SetTimer(None, 0, CLOSING_DELAY_MS, None) });
                }
                (Command::Close, None) => break 'pump,
                (Command::Close, Some(_)) => {}
            }
        }

        // SAFETY: `message` is a valid out pointer.
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        match result.0 {
            -1 | 0 => break,
            _ if message.message == WM_APP => {}
            _ if message.message == WM_TIMER && Some(message.wParam.0) == closing_timer => {
                // SAFETY: the timer was created by this thread without a window.
                let _ = unsafe { KillTimer(None, message.wParam.0) };
                break;
            }
            _ => {
                // SAFETY: `message` was filled in by `GetMessageW`.
                let _ = unsafe { TranslateMessage(&message) };
                // SAFETY: as above.
                unsafe { DispatchMessageW(&message) };
            }
        }
    }

    drop(view);
    debug!("Destroyed the Teams call remoting WebView");
    if com.is_ok() {
        // SAFETY: balances the successful `CoInitializeEx` above, after every COM object of this thread is released.
        unsafe { CoUninitialize() };
    }
}

fn create_view(output: &ChannelOutput, options: &WebViewOptions) -> Result<View, webview2_com::Error> {
    let window = create_window()?;
    let environment = create_environment(options)?;

    let (sender, receiver) = mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: `window` is a live window of this thread.
            unsafe { environment.CreateCoreWebView2Controller(window, &handler) }
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error_code, controller| {
            error_code?;
            let _ = sender.send(controller.ok_or_else(|| windows::core::Error::from(E_POINTER)));
            Ok(())
        }),
    )?;
    let controller = receiver.recv().map_err(|_| webview2_com::Error::SendError)??;

    let bounds = RECT {
        left: 0,
        top: 0,
        right: VIEW_WIDTH,
        bottom: VIEW_HEIGHT,
    };
    // SAFETY: COM calls on objects of this thread, here and below.
    unsafe { controller.SetBounds(bounds) }?;
    // SAFETY: as above.
    unsafe { controller.SetIsVisible(true) }?;
    // SAFETY: as above.
    let webview = unsafe { controller.CoreWebView2() }?;
    // SAFETY: as above.
    let settings = unsafe { webview.Settings() }?;
    // SAFETY: as above.
    unsafe { settings.SetAreDevToolsEnabled(options.dev_tools) }?;
    // SAFETY: as above.
    unsafe { settings.SetAreDefaultContextMenusEnabled(options.dev_tools) }?;
    // SAFETY: as above.
    unsafe { settings.SetIsStatusBarEnabled(false) }?;
    let view = View {
        window,
        controller,
        webview,
    };
    add_handlers(&view.webview, output, options)?;
    Ok(view)
}

fn create_window() -> windows::core::Result<HWND> {
    // SAFETY: no preconditions; `None` names the executable.
    let instance = unsafe { GetModuleHandleW(None) }?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: w!("IronRdpTeamsWebView"),
        ..Default::default()
    };
    // Registering twice fails harmlessly; the first registration stays valid.
    // SAFETY: the class names a static string and a window procedure that lives for the whole program.
    unsafe { RegisterClassW(&class) };
    // SAFETY: the class and window names are static strings, and the window is never shown.
    return unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("IronRdpTeamsWebView"),
            w!("Teams call remoting"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            VIEW_WIDTH,
            VIEW_HEIGHT,
            None,
            None,
            Some(instance.into()),
            None,
        )
    };

    extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        // SAFETY: forwards the arguments the system passed.
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
}

fn create_environment(options: &WebViewOptions) -> Result<ICoreWebView2Environment, webview2_com::Error> {
    let environment_options = CoreWebView2EnvironmentOptions::default();
    // SAFETY: the options object is not shared yet.
    unsafe { environment_options.set_additional_browser_arguments(BROWSER_ARGUMENTS.to_owned()) };
    let environment_options: ICoreWebView2EnvironmentOptions = environment_options.into();
    let user_data_folder = options
        .user_data_folder
        .clone()
        .or_else(default_user_data_folder)
        .map(|folder| folder.to_string_lossy().into_owned());

    let (sender, receiver) = mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            let folder = user_data_folder.as_deref().map(CoTaskMemPWSTR::from);
            let folder = folder
                .as_ref()
                .map_or(PCWSTR::null(), |folder| *folder.as_ref().as_pcwstr());
            // SAFETY: the folder string outlives the call, and the handler is a live COM object.
            unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), folder, &environment_options, &handler) }
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error_code, environment| {
            error_code?;
            let _ = sender.send(environment.ok_or_else(|| windows::core::Error::from(E_POINTER)));
            Ok(())
        }),
    )?;
    Ok(receiver.recv().map_err(|_| webview2_com::Error::SendError)??)
}

fn default_user_data_folder() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("IronRDP").join("TeamsWebView"))
}

/// Relays page messages, reports load outcomes, and keeps the view on allowed pages.
///
/// UNTESTED: blocking navigations to pages that are not allowed and dropping their messages, in both directions; no
/// test runs WebView2.
fn add_handlers(
    webview: &ICoreWebView2,
    output: &ChannelOutput,
    options: &WebViewOptions,
) -> windows::core::Result<()> {
    let mut token = 0i64;

    // Page to session.
    let page_output = output.clone();
    let handler = WebMessageReceivedEventHandler::create(Box::new(move |_sender, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut source = PWSTR(ptr::null_mut());
        // SAFETY: `source` is a valid out pointer, released by `CoTaskMemPWSTR`.
        unsafe { args.Source(&mut source) }?;
        let source = CoTaskMemPWSTR::from(source).to_string();
        if !is_allowed_url(&source) {
            warn!(%source, "Dropping a message from a page that is not allowed");
            return Ok(());
        }
        let mut text = PWSTR(ptr::null_mut());
        // SAFETY: `text` is a valid out pointer, released by `CoTaskMemPWSTR`.
        let text = if unsafe { args.TryGetWebMessageAsString(&mut text) }.is_ok() {
            CoTaskMemPWSTR::from(text).to_string()
        } else {
            let mut json = PWSTR(ptr::null_mut());
            // SAFETY: as above.
            unsafe { args.WebMessageAsJson(&mut json) }?;
            CoTaskMemPWSTR::from(json).to_string()
        };
        if is_page_log(&text) {
            debug!(message = %text, "WebView page log");
        } else {
            page_output.send(ClientMessage::Page(text).into_dvc_message());
        }
        Ok(())
    }));
    // SAFETY: registers a live handler on a view of this thread.
    unsafe { webview.add_WebMessageReceived(&handler, &mut token) }?;

    // Only allowed pages load: the session's page could otherwise navigate to, or be redirected to, another one, which
    // would then exchange the session's messages.
    let handler = NavigationStartingEventHandler::create(Box::new(move |_sender, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut uri = PWSTR(ptr::null_mut());
        // SAFETY: `uri` is a valid out pointer, released by `CoTaskMemPWSTR`.
        unsafe { args.Uri(&mut uri) }?;
        let uri = CoTaskMemPWSTR::from(uri).to_string();
        if !is_allowed_url(&uri) {
            warn!(%uri, "Blocking a navigation to a page that is not allowed");
            // SAFETY: as above.
            unsafe { args.SetCancel(true) }?;
        }
        Ok(())
    }));
    // SAFETY: as above.
    unsafe { webview.add_NavigationStarting(&handler, &mut token) }?;

    // Load outcome.
    let init_output = output.clone();
    let init_options = options.clone();
    let handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut success = windows::core::BOOL::default();
        // SAFETY: `success` is a valid out pointer.
        unsafe { args.IsSuccess(&mut success) }?;
        let status = if success.as_bool() { 0 } else { E_FAIL.0 };
        if status < 0 {
            let mut error = Default::default();
            // SAFETY: `error` is a valid out pointer.
            let _ = unsafe { args.WebErrorStatus(&mut error) };
            warn!(?error, "The call remoting page did not load");
        }
        send_init(&init_output, &init_options, status);
        Ok(())
    }));
    // SAFETY: as above.
    unsafe { webview.add_NavigationCompleted(&handler, &mut token) }?;

    // Camera and microphone only for allow-listed pages; nothing else.
    let handler = PermissionRequestedEventHandler::create(Box::new(move |_sender, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut uri = PWSTR(ptr::null_mut());
        let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
        // SAFETY: `uri` is a valid out pointer.
        unsafe { args.Uri(&mut uri) }?;
        // The string the view allocated is released when this drops.
        let uri = CoTaskMemPWSTR::from(uri).to_string();
        // SAFETY: `kind` is a valid out pointer.
        unsafe { args.PermissionKind(&mut kind) }?;
        let media = kind == COREWEBVIEW2_PERMISSION_KIND_CAMERA || kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE;
        let allow = media && is_allowed_url(&uri);
        debug!(%uri, kind = kind.0, allow, "WebView permission request");
        let state = if allow {
            COREWEBVIEW2_PERMISSION_STATE_ALLOW
        } else {
            COREWEBVIEW2_PERMISSION_STATE_DENY
        };
        // SAFETY: as above.
        unsafe { args.SetState(state) }
    }));
    // SAFETY: as above.
    unsafe { webview.add_PermissionRequested(&handler, &mut token) }?;

    // The hidden view opens no windows.
    let handler = NewWindowRequestedEventHandler::create(Box::new(move |_sender, args| {
        if let Some(args) = args {
            // SAFETY: as above.
            unsafe { args.SetHandled(true) }?;
        }
        Ok(())
    }));
    // SAFETY: as above.
    unsafe { webview.add_NewWindowRequested(&handler, &mut token) }?;

    Ok(())
}

fn navigate(webview: &ICoreWebView2, url: &str) -> windows::core::Result<()> {
    let url = CoTaskMemPWSTR::from(url);
    // SAFETY: the URL string outlives the call.
    unsafe { webview.Navigate(*url.as_ref().as_pcwstr()) }
}

/// Posts `text` to the page, unless the view shows a page that is not allowed.
fn post(webview: &ICoreWebView2, text: &str) {
    let mut source = PWSTR(ptr::null_mut());
    // SAFETY: `source` is a valid out pointer, released by `CoTaskMemPWSTR`.
    if let Err(error) = unsafe { webview.Source(&mut source) } {
        debug!(%error, "Unable to read the page address");
        return;
    }
    let source = CoTaskMemPWSTR::from(source).to_string();
    if !is_allowed_url(&source) {
        debug!(%source, "Dropping a session message: the view does not show an allowed page");
        return;
    }
    let text = CoTaskMemPWSTR::from(text);
    // SAFETY: the message string outlives the call.
    if let Err(error) = unsafe { webview.PostWebMessageAsString(*text.as_ref().as_pcwstr()) } {
        debug!(%error, "Unable to post a message to the page");
    }
}
