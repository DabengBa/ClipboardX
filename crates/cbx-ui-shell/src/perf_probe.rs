//! Feature-gated process and UI measurements against a fresh synthetic dataset.

mod window;

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use cbx_host::perf_probe::{PerfProbeDirectory, PerfProbeHostOptions, PerfProbeSeed};
use cbx_platform::PlatformBundle;
use gpui_kit::AsyncApp;

use crate::perf_probe_args::options::{Options, Stage};
use crate::shell_ports::{ShellControllerPorts, WorkspacePorts};
use crate::startup::{bootstrap_probe_host, build_gpui_application};

type ProbeResult<T> = Result<T, Box<dyn std::error::Error>>;

pub(crate) struct ProbeHost {
    pub(crate) platform: Arc<PlatformBundle>,
    pub(crate) workspace: Option<WorkspacePorts>,
    pub(crate) shell: Option<ShellControllerPorts>,
    pub(crate) create_tray: Box<dyn Fn() -> bool>,
    pub(crate) reclaim: Box<dyn Fn()>,
    pub(crate) shutdown: Box<dyn Fn()>,
}

struct Events {
    started: Instant,
    output: RefCell<File>,
}

impl Events {
    fn open(directory: &Path, started: Instant, stage: Stage) -> io::Result<Self> {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("perf-events.tsv"))?;
        writeln!(output, "elapsed_us\tpid\tevent\tdetail")?;
        writeln!(
            output,
            "0\t{}\tstart\tstage={}",
            std::process::id(),
            stage.name()
        )?;
        output.flush()?;
        Ok(Self {
            started,
            output: RefCell::new(output),
        })
    }

    fn write(&self, event: &'static str, detail: &str) -> io::Result<()> {
        let mut output = self.output.borrow_mut();
        writeln!(
            output,
            "{}\t{}\t{}\t{}",
            self.started.elapsed().as_micros(),
            std::process::id(),
            event,
            detail.replace(['\t', '\r', '\n'], " ")
        )?;
        output.flush()
    }
}

pub(crate) fn run(args: &[OsString]) -> ExitCode {
    let started = Instant::now();
    match run_probe(args, started) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ClipboardX performance probe failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_probe(args: &[OsString], started: Instant) -> ProbeResult<()> {
    let options = Options::parse(args)?;
    let directory = PerfProbeDirectory::create(&options.path)?;
    if options.stage == Stage::A {
        let events = Events::open(directory.path(), started, options.stage)?;
        events.write("ready", "host=false;gpui=false;window=false")?;
        std::thread::sleep(options.hold);
        events.write("finish", "")?;
        return Ok(());
    }

    let stage = options.stage;
    if matches!(stage, Stage::BStorage | Stage::BIndex) {
        let indexed = stage == Stage::BIndex;
        let state = cbx_host::host::storage_worker::probe_repositories(&directory, indexed)?;
        let events = Events::open(directory.path(), started, stage)?;
        events.write(
            "ready",
            &format!("storage=true;index={indexed};platform=false;gpui=false"),
        )?;
        std::thread::sleep(options.hold);
        drop(state);
        events.write("finish", "")?;
        return Ok(());
    }
    let seed = match stage {
        Stage::BEmpty => PerfProbeSeed::Empty,
        Stage::B40 => PerfProbeSeed::History40,
        Stage::GImageBaseline
        | Stage::GImage
        | Stage::GPreview
        | Stage::HRetain
        | Stage::HDestroy
        | Stage::HRebuild => PerfProbeSeed::History51Image,
        _ => PerfProbeSeed::History51,
    };
    let runtime = bootstrap_probe_host(
        &directory,
        PerfProbeHostOptions {
            seed,
            listener: stage.listener(),
            isolated_listener: options.isolated_listener,
        },
        stage,
    );
    let events = Rc::new(Events::open(directory.path(), started, stage)?);
    let mut runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            events.write("failure", &error.to_string())?;
            return Err(error.into());
        }
    };
    events.write("host_ready", "")?;
    if matches!(
        stage,
        Stage::BEmpty | Stage::B40 | Stage::B51 | Stage::CListener | Stage::CTray | Stage::CBoth
    ) {
        let result = run_headless(&options, &runtime, &events);
        (runtime.shutdown)();
        match result {
            Ok(()) => events.write("finish", "")?,
            Err(error) => {
                events.write("failure", &error.to_string())?;
                return Err(error);
            }
        }
        return Ok(());
    }

    let quit_requested = Rc::new(Cell::new(false));
    let quit_in_app = Rc::clone(&quit_requested);
    let shutdown_outside_app = Rc::new(runtime.shutdown);
    let shutdown_inside_app = Rc::clone(&shutdown_outside_app);
    runtime.shutdown = Box::new(|| {});
    let events_in_app = Rc::clone(&events);
    let minimized = matches!(
        options.stage,
        Stage::FWake | Stage::FFocus | Stage::FCycle | Stage::DMinimized
    );
    let managed = minimized
        && cbx_ui_core::platform_bridge::static_capabilities()
            .supports_windowless_graphics_session();
    let app = build_gpui_application(minimized);
    let app = match std::env::var("CBX_PERF_RENDERER").as_deref() {
        Ok("cpu") => app.with_renderer_preference(Some(false), || None),
        Ok("gpu") => app.with_renderer_preference(Some(true), || None),
        Ok("auto") => {
            let display = Arc::clone(&runtime.platform.display);
            app.with_renderer_preference(None, move || display.max_monitor_scale_factor())
        }
        _ => app,
    };
    app.run(move |cx| {
        if managed {
            crate::window_session::manage_windowless_session(
                cx,
                Arc::clone(&runtime.platform.window_frame),
            );
        }
        cx.spawn(async move |cx| {
            let result = run_gui(&options, &mut runtime, &events_in_app, cx).await;
            shutdown_inside_app();
            let terminal_record = match result {
                Ok(()) => events_in_app.write("finish", ""),
                Err(error) => {
                    eprintln!("ClipboardX performance probe failed: {error}");
                    if let Err(write_error) = events_in_app.write("failure", &error.to_string()) {
                        eprintln!(
                            "ClipboardX performance probe event could not be written: {write_error}"
                        );
                    }
                    std::process::exit(1);
                }
            };
            if let Err(error) = terminal_record {
                eprintln!("ClipboardX performance probe event could not be written: {error}");
                std::process::exit(1);
            }
            quit_in_app.set(true);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    if !quit_requested.get() {
        events.write("failure", "GUI exited before the probe completed")?;
        shutdown_outside_app();
        return Err("GUI exited before the probe completed".into());
    }
    Ok(())
}

fn run_headless(options: &Options, runtime: &ProbeHost, events: &Events) -> ProbeResult<()> {
    if options.stage.listener() {
        events.write("listener_started", "isolated=true;capture_paused=true")?;
    }
    if matches!(options.stage, Stage::CTray | Stage::CBoth) {
        if !(runtime.create_tray)() {
            return Err("native tray could not be created in this session".into());
        }
        events.write("tray_created", "")?;
    }
    events.write("ready", "host=true;gpui=false;window=false")?;
    std::thread::sleep(options.hold);
    Ok(())
}

async fn run_gui(
    options: &Options,
    runtime: &mut ProbeHost,
    events: &Events,
    cx: &mut AsyncApp,
) -> ProbeResult<()> {
    events.write("gpui_ready", "")?;
    if matches!(options.stage, Stage::D | Stage::DMinimized) {
        if options.stage == Stage::DMinimized {
            let managed = cbx_ui_core::platform_bridge::static_capabilities()
                .supports_windowless_graphics_session();
            let (empty, detached) = cx.update(|cx| {
                (
                    cx.windows().is_empty(),
                    cx.graphical_environment().is_none(),
                )
            });
            if !empty || (managed && !detached) {
                return Err("minimized startup unexpectedly created a window or session".into());
            }
            events.write(
                "minimized",
                &format!("managed={managed};session_detached={}", managed && detached),
            )?;
        }
        events.write("ready", "host=true;gpui=true;window=false")?;
        cx.background_executor().timer(options.hold).await;
        return Ok(());
    }
    if matches!(options.stage, Stage::HCapsuleOff | Stage::HCapsuleOn) {
        return window::run_capsule(options, runtime, events, cx).await;
    }
    window::run(options, runtime, events, cx).await
}
