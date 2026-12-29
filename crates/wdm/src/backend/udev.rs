//! The real backend: DRM/KMS, libinput and libseat, with no kiosk compositor.
//!
//! wdm is the compositor. It takes DRM master itself, drives the connectors
//! directly, and hosts the greeter as an ordinary Wayland client.
//!
//! Login is a **handoff, not a nesting**. When a session launches, everything
//! holding the display — the DRM device, the renderer, libinput, and the libseat
//! session itself — is dropped, so the user's compositor can acquire real DRM
//! master on the same VT. wdm then waits for the session to exit and takes the
//! seat back. Between the release and the user's compositor coming up nothing
//! owns the display; that black moment is what every display manager does.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::drm::compositor::FrameFlags;
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements};
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, DrmEvent, DrmNode};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::input::InputEvent;
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::session::Session;
use smithay::backend::udev::{UdevBackend, UdevEvent, all_gpus, primary_gpu};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::{EventLoop, LoopHandle, RegistrationToken};
use smithay::reexports::drm::control::{Device as ControlDevice, ResourceHandles, connector, crtc};
use smithay::reexports::input::Libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_server::{Display, DisplayHandle, backend::GlobalId};
use smithay::utils::DeviceFd;

use crate::comp::{LoopData, Wdm};
use crate::config::{self, Config};
use crate::login::Action;
use crate::render::WdmElement;

use super::seat::{self, SeatSession};
use super::{Handled, Request, handle_action, poll_greeter};

/// Formats tried for the primary plane, in order. Both are ubiquitous; `Argb`
/// first so a greeter that draws translucency gets it.
const COLOR_FORMATS: &[Fourcc] = &[Fourcc::Argb8888, Fourcc::Xrgb8888];

/// How long [`Udev::new`] keeps retrying before it lets go of what it has.
///
/// It covers the seat *and* the GPU, because the settling race is the same one
/// twice: after a session exits, logind needs a moment to tear the previous
/// session down, and the compositor that just released the DRM node needs a
/// moment for the kernel to actually free it — `DrmDevice::new` runs immediately
/// after. Neither is the end when it is over: [`wait_for_seat`] is what follows,
/// with the display released. Exiting would leave the machine with no login prompt
/// at all, for good after five times, with `Restart=always` and `StartLimitBurst=5`
/// in the unit.
const STARTUP_RETRY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`wait_for_seat`] waits from one try to the next. seatd logs each that
/// it refuses, and this may go on for long.
const SEAT_POLL: Duration = Duration::from_secs(1);

/// How long the display is left alone when the GPU could not be used for all of
/// [`STARTUP_RETRY_TIMEOUT`]. Until the next try the console takes keys again, so
/// that whoever has to see to it can switch to another one, where wdm leaves them
/// alone (see [`wait_for_seat`]). Twice as long after each try that failed, up to
/// [`MAX_GPU_PAUSE`]: a GPU that never works is no reason to fill the log.
const GPU_PAUSE: Duration = Duration::from_secs(10);

/// See [`GPU_PAUSE`].
const MAX_GPU_PAUSE: Duration = Duration::from_secs(60);

/// The highest VT that Linux has, `MAX_NR_CONSOLES`.
const MAX_VT: u32 = 63;

/// How long a pass waits for events when the last one drew nothing.
///
/// See [`pump`]: this is the idle rate, not a responsiveness floor.
const IDLE_TIMEOUT: Duration = Duration::from_millis(200);

/// How long a pass waits after one that drew.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

type Allocator = GbmAllocator<DrmDeviceFd>;
type Exporter = GbmFramebufferExporter<DrmDeviceFd>;
type OutputManager = DrmOutputManager<Allocator, Exporter, (), DrmDeviceFd>;
type Compositor = DrmOutput<Allocator, Exporter, (), DrmDeviceFd>;

/// Everything that holds the display, grouped so it can be dropped as a unit.
///
/// Releasing DRM master means dropping *every* handle to the device, including
/// the clone libinput holds through the session interface. Keeping them in one
/// struct is what makes the handoff reliable rather than a game of finding the
/// last stray clone.
struct Device {
    output_manager: OutputManager,
    renderer: GlesRenderer,
    /// One entry per active CRTC.
    outputs: HashMap<crtc::Handle, Head>,
    /// The message the rasters below were built for. Emptied when it changes,
    /// which is the only thing that invalidates them.
    error_reason: String,
    /// The give-up screen, rasterised once **per output size** and reused. One
    /// slot keyed on `(reason, size)` was not enough: it is consulted once per
    /// head, so two monitors of different resolutions alternated the key and
    /// rebuilt it twice a tick — and `errscreen::render` allocates a full
    /// framebuffer (33MB at 4K) and re-rasterises every glyph each time, on the
    /// one path that runs when everything else has already failed.
    error_screens: HashMap<(i32, i32), MemoryRenderBuffer>,
    /// The DRM event source, removed before the device is dropped.
    drm_token: RegistrationToken,
    /// udev reports device removal by device id, not by path, so the id is what
    /// wdm has to match against.
    device_id: libc::dev_t,
    /// What the seat handed out, to be handed back. Last, because fields are dropped
    /// in order and all of the above use a duplicate of it.
    seat_fd: OwnedFd,
}

/// A [`Device`] that has not got its descriptor yet.
struct BroughtUp {
    node: DrmNode,
    output_manager: OutputManager,
    renderer: GlesRenderer,
    drm_token: RegistrationToken,
}

impl BroughtUp {
    fn into_device(self, seat_fd: OwnedFd) -> Device {
        Device {
            output_manager: self.output_manager,
            renderer: self.renderer,
            outputs: HashMap::new(),
            error_reason: String::new(),
            error_screens: HashMap::new(),
            drm_token: self.drm_token,
            device_id: self.node.dev_id(),
            seat_fd,
        }
    }
}

/// A CRTC driving one connector, and the Wayland output that represents it.
struct Head {
    compositor: Compositor,
    output: Output,
    /// The advertised `wl_output`. Kept because it is the only handle that can
    /// withdraw the global again: `Output` has no `Drop` that removes it, and
    /// the global's own data holds a strong `Output` clone, so dropping the head
    /// alone leaks both. Without this a greeter never sees `global_remove` for
    /// an unplugged monitor, and every login cycle adds one global per
    /// connector for the lifetime of the process.
    global: GlobalId,
    /// Tracked here rather than asked of the compositor, because deciding whether
    /// an output survived a hotplug means comparing against the connectors the
    /// kernel now reports.
    connector: connector::Handle,
}

/// The backend's own state, separate from the compositor's.
struct Udev {
    session: SeatSession,
    libinput: Libinput,
    input_token: RegistrationToken,
    udev_token: RegistrationToken,
    session_token: RegistrationToken,
    device: Option<Device>,
    /// False while the session is inactive (another VT is in front). Rendering
    /// and input are both suspended, because touching DRM without master fails
    /// and delivering input to a greeter nobody can see is pointless.
    active: bool,
    /// The display has to be released and taken anew.
    start_over: Option<StartOver>,
}

/// Why the display has to be taken anew.
#[derive(Debug, Clone, Copy)]
enum StartOver {
    /// The seat is gone, and all that was opened on it is of no use any more.
    SeatLost,
    /// The GPU cannot be used yet.
    GpuBusy,
}

/// Why [`pump`] ended.
enum Pumped {
    /// This user's session has been validated and is to have the display.
    HandOff(String),
    /// The display has to be taken anew.
    StartOver(StartOver),
    /// Something asked wdm to stop.
    Stopped,
}

pub fn run(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut event_loop: EventLoop<'static, LoopData> = EventLoop::try_new()?;
    let mut display: Display<Wdm> = Display::new()?;
    let loop_handle = event_loop.handle();

    // `build` registers the SIGTERM/SIGINT source, on the long-lived loop handle
    // rather than per generation: it is what makes `systemctl stop wdm` end the
    // pump below instead of killing wdm outright and orphaning the greeter.
    let (state, socket_name) = super::setup::build(&mut display, &loop_handle, config, true)?;
    let mut data = LoopData { state, display };

    let vt = data.state.config.vt;
    let mut gpu_pause = GPU_PAUSE;
    let mut had_no_gpu = false;

    loop {
        let mut udev = match Udev::new(&loop_handle, &mut data, vt) {
            Ok(udev) => udev,
            // Somebody else holds the seat, or nobody hands it out. Nothing has
            // been registered yet, so this can start over. `wait_for_seat` logs it.
            Err(e) if matches!(e.downcast_ref(), Some(seat::Error::Open(_))) => {
                if !wait_for_seat(&mut event_loop, &mut data, &loop_handle, vt, Duration::ZERO) {
                    log::info!("shutting down");
                    return Ok(());
                }
                continue;
            }
            Err(e) => return Err(e),
        };

        if udev.device.is_some() && std::mem::take(&mut had_no_gpu) {
            forgive_greeter(&mut data);
        }

        let pumped = match udev.start_over {
            Some(why) => Pumped::StartOver(why),
            None => {
                gpu_pause = GPU_PAUSE;
                super::setup::start(&mut data, &loop_handle, &socket_name);
                pump(&mut event_loop, &mut data, &mut udev, &loop_handle)?
            }
        };
        had_no_gpu |= udev.device.is_none();
        let handoff = match pumped {
            Pumped::HandOff(username) => Ok(username),
            Pumped::StartOver(why) => Err(why),
            Pumped::Stopped => {
                // The loop ended without a launch: a signal asked wdm to stop. The
                // greeter is killed by Greeter's Drop as `data` goes out of scope.
                log::info!("shutting down");
                return Ok(());
            }
        };

        // Everything that holds the display goes now, in this order: greeter
        // first so it stops drawing, then the device, then the seat.
        data.state.greeter.kill();
        // Layers, cursor and focus together: the cursor status in particular is
        // a reference to a surface of the client about to be reaped, and the
        // next generation renders it. See Wdm::forget_greeter.
        data.state.forget_greeter();
        udev.release(&loop_handle, &data.state.display.clone());
        drop(udev);

        let username = match handoff {
            Ok(username) => username,
            // A greeter that had nothing to draw on for a while is started anew,
            // as after a session: the outputs it knew are gone. What was typed
            // into it goes with it, and the rate limit does not (Login::reset).
            Err(why) => {
                let pause = match why {
                    StartOver::SeatLost => Duration::ZERO,
                    StartOver::GpuBusy => {
                        let pause = gpu_pause;
                        gpu_pause = (gpu_pause * 2).min(MAX_GPU_PAUSE);
                        pause
                    }
                };
                if !wait_for_seat(&mut event_loop, &mut data, &loop_handle, vt, pause) {
                    log::info!("shutting down");
                    return Ok(());
                }
                log::info!("taking the seat back");
                continue;
            }
        };

        // Only now. `launch` is what makes the helper run pam_open_session, and
        // the whole reason the helper exists is that this line comes after the
        // three above rather than before them: a module that forks and exits
        // inside pam_sm_open_session — pam_kwallet5 does, on its error path —
        // used to inherit wdm's live EGL context and run the driver's atexit
        // handlers against GPU state it shared with the parent, which on NVIDIA
        // faulted wdm's own channel and killed the compositor mid-login. There
        // is now no DRM device, no renderer and no seat anywhere in this process
        // when that call is made, and PAM does not run in this process at all.
        //
        // The price is that a failure from here on cannot be shown immediately:
        // the greeter is dead. It becomes the next greeter's `last_error`.
        log::info!("handing the display to {username}'s session");
        data.state.login.launch();

        // The helper forks the session, waits for it, and reports how it ended.
        // wdm is not the session's parent and could not wait for it even if it
        // wanted to — which is the point: the session had to be forked from the
        // process that ran open_session, or loginuid, the session keyring, the
        // mount namespace and ambient capabilities reach nothing.
        let outcome = super::wait_for_session(&mut event_loop, &mut data);

        // Releases wdm's end so the reader thread stops and reaps the helper.
        // pam_close_session is the helper's own, paired on the handle that
        // opened the session.
        data.state.login.end_session();

        match outcome {
            crate::login::SessionOutcome::Ended { status, ran_for }
                if ran_for < Duration::from_secs(2) =>
            {
                // A session that dies immediately is a broken Exec or a
                // compositor that cannot start. Say so, or the user just sees
                // the login screen reappear.
                let reason = format!("session exited immediately ({status}) after {ran_for:?}");
                log::error!("{reason}");
                data.state.login.set_last_error(reason);
            }
            crate::login::SessionOutcome::Ended { status, .. } => {
                log::info!("session for {username} exited: {status}");
            }
            crate::login::SessionOutcome::Failed(reason) => {
                let reason = format!("could not start session: {reason}");
                log::error!("{reason}");
                data.state.login.set_last_error(reason);
            }
        }

        data.state.login.reset();
        // As on every other greeter-death path: the old greeter's objects belong
        // to a connection that is gone, and relying on its destroyed() being
        // dispatched before the next greeter binds is timing, not a guarantee.
        data.state.login.clear_bindings();

        // Signals arrive on a signalfd that only event_loop.dispatch reads.
        // `wait_for_session` above does dispatch, so a SIGTERM sent during the
        // user's session is usually already handled by the time this runs — but
        // one that arrived in the window between that loop's last dispatch and
        // here is still pending, and starting the next generation before reading
        // it would grab the seat, VT_ACTIVATE back to wdm's VT and flash a
        // greeter at someone who asked wdm to stop, while systemd waits out
        // TimeoutStopSec and then SIGKILLs. One non-blocking pass lets the
        // handler speak first. Sources belonging to the released generation are
        // gone by now, so this pass sees only the long-lived ones.
        if let Err(e) = event_loop.dispatch(Some(Duration::ZERO), &mut data) {
            log::error!("draining pending signals: {e}");
        }
        if !data.state.running {
            // The greeter is already dead and the seat released; Drop does the
            // rest as `data` goes out of scope.
            log::info!("shutting down");
            return Ok(());
        }

        log::info!("taking the seat back");
    }
}

/// Wait until somebody hands out the seat again. False if wdm is to stop before.
///
/// For `pause` at least, unless somebody comes back to wdm's VT from another one:
/// they may have seen to what was wrong, and want to log in.
///
/// For as long as it takes, unlike [`Udev::new`]: exiting would not bring it back,
/// and five exits within a minute are the last that systemd restarts. A seatd that
/// is away for a while, or a session that ends late, would leave a machine with no
/// login prompt even once the seat is free.
///
/// Only while wdm's own VT is in front, because the seat is taken there:
/// [`Udev::new`] switches to it. Whoever is on another console, to repair seatd or
/// to end the session that has the seat, would be thrown off it, and again after
/// every time the seat turns out not to be free on that VT. The login screen is
/// back once they return.
fn wait_for_seat(
    event_loop: &mut EventLoop<'static, LoopData>,
    data: &mut LoopData,
    loop_handle: &LoopHandle<'static, LoopData>,
    vt: u32,
    pause: Duration,
) -> bool {
    if pause.is_zero() {
        log::warn!("waiting for the seat, on vt {vt}");
    } else {
        log::warn!("the gpu cannot be used, next try on vt {vt} in {pause:?}");
    }
    // A greeter that crashed just before would be started with nothing to draw on.
    super::disarm_respawn(data, loop_handle);
    forget_login(data);

    let mut told = false;
    // Set while another VT is in front, for when ours is again.
    let mut has_returned = false;
    let pause_ends = Instant::now() + pause;
    let mut next = Instant::now() + SEAT_POLL;
    loop {
        // Not a sleep: this is what hears of `systemctl stop`.
        let left = next.saturating_duration_since(Instant::now());
        if let Err(e) = event_loop.dispatch(Some(left), data) {
            log::error!("waiting for the seat: {e}");
            std::thread::sleep(SEAT_POLL);
        }
        // Again: what a greeter wrote before it was killed is read only now, and
        // would have a PAM helper wait for answers that nobody gives.
        forget_login(data);
        if !data.state.running {
            return false;
        }
        if Instant::now() < next {
            continue;
        }
        next = Instant::now() + SEAT_POLL;

        // A vt that does not exist never comes to the front. The greeter is shown on
        // whichever is there, then (see `activate_vt`).
        if vt <= MAX_VT && foreground_vt().is_some_and(|it| it != vt) {
            has_returned = true;
            continue;
        }
        if !has_returned && Instant::now() < pause_ends {
            continue;
        }
        match seat::open() {
            Ok(_) => return true,
            Err(e) if !told => {
                // libseat tries one backend after another and says only ENOSYS when all
                // fail, which is not why seatd refused.
                log::warn!("nobody hands out the seat, or somebody else has it ({e})");
                told = true;
            }
            Err(_) => {}
        }
    }
}

/// Give a greeter that was given up another chance, now that there is a GPU: one that
/// cannot run without has used up its tries by then.
fn forgive_greeter(data: &mut LoopData) {
    data.state.greeter.forgive();
    data.state.give_up_reason = None;
}

/// Drop what a greeter that is gone has begun, and what the lost seat still had to
/// say.
fn forget_login(data: &mut LoopData) {
    data.state.login.reset();
    data.state.login.clear_bindings();
    data.state.pending_actions.clear();
    data.state.requests.clear();
}

/// Run the event loop until a session should be launched, the seat is gone, or
/// wdm should exit.
///
/// The session itself is held in the `Login` and is started by the caller, after
/// the display has been released.
fn pump(
    event_loop: &mut EventLoop<'static, LoopData>,
    data: &mut LoopData,
    udev: &mut Udev,
    loop_handle: &LoopHandle<'static, LoopData>,
) -> Result<Pumped, Box<dyn std::error::Error>> {
    while data.state.running {
        udev.drain_requests(data, loop_handle);
        poll_greeter(data, loop_handle);
        data.state.cleanup_popups();

        if let Handled::HandOff { username } = handle_action(data, loop_handle) {
            return Ok(Pumped::HandOff(username));
        }

        // After the handoff, which gives the seat up anyway.
        if let Some(why) = udev.start_over {
            return Ok(Pumped::StartOver(why));
        }

        let drew = udev.active && udev.render(data);

        // Flush what this pass generated before blocking; see LoopData::dispatch.
        if let Err(e) = data.dispatch() {
            log::error!("dispatching clients: {e}");
        }

        // Frame pacing, and nothing else. It is *not* what keeps wdm responsive:
        // a VT switch arrives on the libseat notifier's fd, input on libinput's,
        // client requests on the display's poll fd, the helper's messages on the
        // auth channel and a `systemctl stop` on the signalfd — all of them
        // registered calloop sources, and calloop wakes on fd readiness whatever
        // the timeout is. What the timeout does is bound how long a pass that
        // nothing woke waits before drawing again, which matters for the first
        // frame after a mode set and for anything a client animates without
        // committing.
        //
        // So it stretches when the last pass committed nothing. An idle login
        // screen was otherwise forced through 60 full passes a second —
        // drain_requests, a `waitpid` for the greeter, a whole popup-tree walk
        // and a rebuild of every element list per output — for smithay's damage
        // check to then throw all of it away. Blocking indefinitely instead
        // would be wrong: a greeter that dies is noticed by `poll_greeter`, and
        // nothing in the loop wakes on SIGCHLD. Its connection closing does wake
        // the display fd, so IDLE_TIMEOUT is the bound for a greeter that
        // manages to die without that happening, not the normal path.
        let timeout = if drew { FRAME_INTERVAL } else { IDLE_TIMEOUT };
        if event_loop.dispatch(Some(timeout), data).is_err() {
            break;
        }
    }

    Ok(Pumped::Stopped)
}

/// The VT that is in front, if the kernel tells.
fn foreground_vt() -> Option<u32> {
    const VT_GETSTATE: libc::c_ulong = 0x5603;

    /// `struct vt_stat` of linux/vt.h.
    #[repr(C)]
    #[derive(Default)]
    struct VtStat {
        active: libc::c_ushort,
        signal: libc::c_ushort,
        state: libc::c_ushort,
    }

    let console = std::fs::File::open("/dev/tty0").ok()?;
    let mut stat = VtStat::default();
    // SAFETY: the ioctl writes one `vt_stat`, which `stat` is, and the descriptor is
    // open for as long as the call takes.
    let result = unsafe {
        libc::ioctl(
            std::os::fd::AsRawFd::as_raw_fd(&console),
            VT_GETSTATE,
            &raw mut stat,
        )
    };
    (result == 0).then_some(stat.active.into())
}

/// Make `vt` the foreground console, going to the kernel rather than the seat.
///
/// [`Udev::new`] calls this *before* opening the seat, because seatd binds a
/// client's session to whichever VT is foreground at that moment
/// (`client->session = seat->cur_vt`) rather than allocating one. A client that
/// opens the seat on tty1 and then asks to switch to tty7 does not move its
/// session — it leaves it behind on a VT that is no longer in front, which
/// deactivates it. An inactive session holds no DRM master, so every commit
/// fails with EACCES and nothing is ever drawn. Switching first means seatd
/// registers wdm against the VT the greeter will actually appear on. The other
/// caller is [`Udev::drain_requests`], where this is the fallback for a VT chord
/// the seat refused, mid-generation and with the seat still held.
///
/// `wait` blocks until the switch has completed. Startup needs that — the seat
/// must not be opened while VT_ACTIVATE is still queued — and the escape-hatch
/// fallback must not do it: that call runs on the thread serving input and the
/// greeter, and waiting there for a switch that may never complete would wedge
/// the compositor in place of the failure it is escaping.
///
/// Deliberately not fatal either way. A machine where the switch fails still
/// gets a greeter if it happens to be on the right VT already, and a display
/// manager that refuses to start because of a VT ioctl is worse than one that
/// tries.
fn activate_vt(vt: u32, wait: bool) {
    // ponytail: ioctls by hand rather than a VT crate — three constants and two
    // calls, and the only alternative worth adding a dependency for would be
    // one that also handled VT_PROCESS signal handshakes, which wdm leaves to
    // libseat.
    const VT_ACTIVATE: libc::c_ulong = 0x5606;
    const VT_WAITACTIVE: libc::c_ulong = 0x5607;

    // /dev/tty0 is the *current* VT whoever opens it, which is what makes it
    // usable from a service with no controlling terminal of its own.
    let console = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty0")
    {
        Ok(console) => console,
        Err(e) => {
            log::warn!("cannot open /dev/tty0 to switch to vt {vt}: {e}");
            return;
        }
    };

    let fd = std::os::fd::AsRawFd::as_raw_fd(&console);

    // SAFETY: both ioctls take an integer by value on a file descriptor this
    // function owns, and neither reads or writes user memory.
    unsafe {
        if libc::ioctl(fd, VT_ACTIVATE, vt as libc::c_int) < 0 {
            log::warn!("switching to vt {vt}: {}", std::io::Error::last_os_error());
            return;
        }

        // Waiting matters: VT_ACTIVATE only queues the switch, and opening the
        // seat before it completes would register the session against the VT
        // being left rather than the one being entered.
        if wait && libc::ioctl(fd, VT_WAITACTIVE, vt as libc::c_int) < 0 {
            log::warn!("waiting for vt {vt}: {}", std::io::Error::last_os_error());
            return;
        }
    }

    if wait {
        log::info!("vt {vt} is foreground");
    } else {
        log::info!("queued a switch to vt {vt}");
    }
}

impl Udev {
    /// Take the seat, open the GPU, and register every event source.
    ///
    /// Both the seat and the GPU are retried until [`STARTUP_RETRY_TIMEOUT`]:
    /// after a session exits, logind needs a moment to release the seat and the
    /// kernel a moment to free the DRM node the session's compositor was
    /// holding, and failing either would leave the machine with no login prompt.
    ///
    /// Finding no GPU at all is a warning rather than an error, which is the one
    /// asymmetry here worth stating: [`Request::DeviceAdded`] is a working
    /// recovery path — it is how a GPU that appears later is picked up — so
    /// exiting instead would burn a `StartLimitBurst` slot on a machine that was
    /// about to work.
    fn new(
        loop_handle: &LoopHandle<'static, LoopData>,
        data: &mut LoopData,
        vt: u32,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // Before the seat, not after. seatd hands a new client whatever VT is
        // *currently* foreground — `client->session = seat->cur_vt` — so the
        // only way to end up on wdm's own VT is to be standing on it already.
        activate_vt(vt, true);

        // One deadline for the whole of this function, not one per step: the two
        // waits are for the same previous session going away, so a seat that
        // took nine seconds must not then grant the GPU another ten.
        let deadline = Instant::now() + STARTUP_RETRY_TIMEOUT;
        let (session, notifier) = loop {
            match seat::open() {
                Ok(pair) => break pair,
                Err(e) if Instant::now() < deadline => {
                    log::debug!("seat not available yet ({e}), retrying");
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(e.into()),
            }
        };

        let seat_name = session.seat();
        log::info!("acquired {seat_name}");

        let session_token = loop_handle.insert_source(notifier, |event, _, data| {
            // A VT switch away pauses the session: DRM commits would fail and
            // input belongs to whoever is in front now.
            data.state.request(match event {
                seat::Event::Activated => Request::SessionActive(true),
                seat::Event::Paused => Request::SessionActive(false),
                seat::Event::Lost => Request::SeatLost,
            });
        })?;

        let mut libinput = Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
        libinput
            .udev_assign_seat(&seat_name)
            .map_err(|()| "assigning libinput to the seat failed")?;

        let input_token = loop_handle.insert_source(
            LibinputInputBackend::new(libinput.clone()),
            |event, _, data| {
                // Device add and remove need no compositor state; everything else
                // goes to the greeter.
                if matches!(
                    event,
                    InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
                ) {
                    return;
                }
                if let Some(vt) = crate::input::handle(&mut data.state, event) {
                    data.state.request(Request::SwitchVt(vt.0));
                }
            },
        )?;

        let udev_backend = UdevBackend::new(&seat_name)?;
        let initial_devices: Vec<PathBuf> = udev_backend
            .device_list()
            .map(|(_, path)| path.to_owned())
            .collect();

        let udev_token = loop_handle.insert_source(udev_backend, |event, _, data| {
            // Queued rather than handled: all three need the backend, which this
            // closure cannot reach.
            data.state.request(match event {
                UdevEvent::Added { path, .. } => Request::DeviceAdded(path),
                UdevEvent::Changed { .. } => Request::RescanConnectors,
                UdevEvent::Removed { device_id } => Request::DeviceRemoved(device_id),
            });
        })?;

        let mut udev = Self {
            session,
            libinput,
            input_token,
            udev_token,
            session_token,
            device: None,
            active: true,
            start_over: None,
        };

        loop {
            // Prefer the GPU logind marks primary; otherwise the first one udev
            // reported. A machine with a discrete and an integrated GPU
            // otherwise gets whichever udev happened to enumerate first.
            //
            // Re-resolved each pass rather than once: on the retry path the
            // reason there is nothing to open may be that udev has not settled
            // either, and a device chosen from a stale enumeration would be
            // retried forever.
            let chosen = primary_gpu(&seat_name)
                .ok()
                .flatten()
                .or_else(|| all_gpus(&seat_name).ok().and_then(|g| g.into_iter().next()))
                .or_else(|| initial_devices.first().cloned());

            match chosen {
                // DrmDevice::new runs here, immediately after the previous
                // session's compositor released the node — the same settling
                // race the seat retry above exists for.
                Some(path) => match udev.open_device(&path, loop_handle, data) {
                    Ok(()) => break,
                    // Nothing can be opened on it any more. The caller releases
                    // what has been registered.
                    Err(e) if !udev.session.is_connected() => {
                        log::warn!("the seat went away while opening {}: {e}", path.display());
                        udev.start_over = Some(StartOver::SeatLost);
                        break;
                    }
                    Err(e) if Instant::now() < deadline => {
                        log::debug!("opening {} failed ({e}), retrying", path.display());
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    // Whoever has it need not be known to the one who handed us the
                    // seat: a compositor that is slow to end may have its devices from
                    // logind, and libseat falls back to a server of its own when seatd
                    // refuses. Exiting would be the last of it after five times.
                    Err(e) => {
                        log::error!("opening {}: {e}", path.display());
                        // One that cannot drive a display at all, perhaps. Only now, so
                        // that the preferred one is not passed over for being busy for
                        // a moment.
                        let others = all_gpus(&seat_name).unwrap_or_default();
                        let is_shown = others
                            .iter()
                            .filter(|it| **it != path)
                            .any(|it| udev.try_other(it, loop_handle, data));
                        if !is_shown {
                            udev.start_over = Some(if udev.session.is_connected() {
                                StartOver::GpuBusy
                            } else {
                                StartOver::SeatLost
                            });
                        }
                        break;
                    }
                },

                None if Instant::now() < deadline => {
                    log::debug!("no gpu on {seat_name} yet, retrying");
                    std::thread::sleep(Duration::from_millis(200));
                }

                // Not fatal, deliberately. Request::DeviceAdded picks up a GPU
                // that appears later, so wdm waits with no outputs rather than
                // exiting — the greeter, the user list and the session list are
                // all still valid, and exiting would spend one of the unit's
                // five restarts on a machine that is only slow to enumerate.
                None => {
                    log::warn!(
                        "no gpu found on {seat_name}; waiting for one to appear, nothing will be drawn until it does"
                    );
                    break;
                }
            }
        }

        // Deliberately no change_vt here. It used to run at this point, and it
        // was the reason nothing ever appeared: seatd registers a session
        // against the VT that was foreground when the seat was opened, so
        // asking it to switch to a *different* VT switches away from the only
        // VT wdm has a session on. The session goes inactive, every page flip
        // fails with EACCES, and the screen stays black on a VT nobody claimed.
        // The switch happens in `activate_vt`, before the seat exists.

        Ok(udev)
    }

    fn open_device(
        &mut self,
        path: &Path,
        loop_handle: &LoopHandle<'static, LoopData>,
        data: &mut LoopData,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let seat_fd = self.session.open(
            path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )?;
        match Self::bring_up(&seat_fd, loop_handle, data) {
            Ok(up) => {
                log::info!("opened {} as {}", path.display(), up.node);
                self.device = Some(up.into_device(seat_fd));
                self.scan_connectors(data);
                Ok(())
            }
            Err(e) => {
                self.hand_back(seat_fd);
                Err(e)
            }
        }
    }

    /// Open a card in place of the preferred one. Only if there is a display on it:
    /// wdm would stay with it, dark, when the preferred one can be used again.
    fn try_other(
        &mut self,
        path: &Path,
        loop_handle: &LoopHandle<'static, LoopData>,
        data: &mut LoopData,
    ) -> bool {
        if let Err(e) = self.open_device(path, loop_handle, data) {
            log::error!("opening {}: {e}", path.display());
            return false;
        }
        if self.has_outputs() {
            return true;
        }
        log::info!("{} has no display", path.display());
        self.close_device(loop_handle, data);
        false
    }

    fn has_outputs(&self) -> bool {
        (self.device.as_ref()).is_some_and(|device| !device.outputs.is_empty())
    }

    /// Let go of the GPU and keep the seat.
    fn close_device(&mut self, loop_handle: &LoopHandle<'static, LoopData>, data: &mut LoopData) {
        let Some(mut device) = self.device.take() else {
            return;
        };
        loop_handle.remove(device.drm_token);
        for (_, head) in device.outputs.drain() {
            data.state.display.remove_global::<Wdm>(head.global);
        }
        let Device {
            output_manager,
            renderer,
            seat_fd,
            ..
        } = device;
        drop((output_manager, renderer));
        self.hand_back(seat_fd);
        data.state.set_outputs(Vec::new());
    }

    /// Tell the seat that a device is not used any more, once nothing else holds it.
    ///
    /// Closing the descriptor is not enough: to the seat the device is still open, and
    /// seatd before 0.9.3 and logind then refuse to open it again. Closing the seat
    /// itself, as [`Udev::release`] has it done, hands back everything.
    fn hand_back(&mut self, seat_fd: OwnedFd) {
        if let Err(e) = self.session.close(seat_fd) {
            log::debug!("{e}");
        }
    }

    /// Everything that is needed to draw on the device that `seat_fd` is.
    fn bring_up(
        seat_fd: &OwnedFd,
        loop_handle: &LoopHandle<'static, LoopData>,
        data: &mut LoopData,
    ) -> Result<BroughtUp, Box<dyn std::error::Error>> {
        let device_fd = DrmDeviceFd::new(DeviceFd::from(seat_fd.try_clone()?));
        let node = DrmNode::from_file(&device_fd)?;

        // Atomic modesetting: the greeter is one fullscreen surface, so there is
        // no reason to fall back to legacy commits.
        let (drm, drm_notifier) = DrmDevice::new(device_fd.clone(), true)?;
        let gbm = GbmDevice::new(device_fd.clone())?;

        // SAFETY: the gbm device outlives the EGL display, which is kept in the
        // renderer stored alongside it below.
        let egl_display = unsafe { EGLDisplay::new(gbm.clone())? };
        let egl_context = EGLContext::new(&egl_display)?;
        // SAFETY: the context is current on this thread and not shared.
        let renderer = unsafe { GlesRenderer::new(egl_context)? };

        let render_formats = renderer
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .copied()
            .collect::<Vec<_>>();

        // Advertised now that a renderer exists to name the formats.
        data.state
            .init_dmabuf(&data.state.display.clone(), render_formats.clone());

        let allocator = GbmAllocator::new(
            gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );
        let exporter = Exporter::new(gbm.clone(), Some(node));

        let output_manager = OutputManager::new(
            drm,
            allocator,
            exporter,
            Some(gbm),
            COLOR_FORMATS.iter().copied(),
            render_formats,
        );

        let drm_token =
            loop_handle.insert_source(drm_notifier, |event, meta, data| match event {
                DrmEvent::VBlank(crtc) => {
                    let _ = meta;
                    data.state.request(Request::VBlank(crtc));
                }
                DrmEvent::Error(e) => log::error!("drm: {e}"),
            })?;

        Ok(BroughtUp {
            node,
            output_manager,
            renderer,
            drm_token,
        })
    }

    /// Bring up an output for every connected connector.
    ///
    /// Called on startup and whenever udev reports the device changed, which is
    /// how monitor hotplug arrives.
    fn scan_connectors(&mut self, data: &mut LoopData) {
        let Some(device) = &mut self.device else {
            return;
        };

        let Ok(resources) = device.output_manager.device().resource_handles() else {
            log::error!("reading drm resources failed");
            return;
        };

        let connected: Vec<connector::Info> = resources
            .connectors()
            .iter()
            // force_probe only where the kernel does not already know: a forced
            // probe is a blocking DDC/EDID round trip of roughly 100ms per
            // connector, and doing it for all of them stalls the event loop
            // every time a cable moves.
            .filter_map(|handle| {
                let device = device.output_manager.device();
                let known = device
                    .get_connector(*handle, false)
                    .ok()
                    .filter(|info| info.state() != connector::State::Unknown);
                known.or_else(|| device.get_connector(*handle, true).ok())
            })
            .filter(|info| info.state() == connector::State::Connected)
            .collect();

        // Outputs whose connector went away must go, or wdm keeps trying to
        // commit to a CRTC that is no longer driving anything.
        let live: Vec<connector::Handle> = connected.iter().map(connector::Info::handle).collect();
        let display = data.state.display.clone();
        device.outputs.retain(|_, head| {
            let keep = live.contains(&head.connector);
            if !keep {
                log::info!("output {} disconnected", head.output.name());
                display.remove_global::<Wdm>(head.global.clone());
            }
            keep
        });

        // Decided while the device is borrowed, acted on after it is released:
        // add_output needs the device mutably too.
        let to_add: Vec<(connector::Info, String)> = connected
            .iter()
            .filter_map(|info| {
                let name = format!("{}-{}", info.interface().as_str(), info.interface_id());
                if device.outputs.values().any(|h| h.output.name() == name) {
                    return None;
                }
                Some((info.clone(), name))
            })
            .collect();

        for (info, name) in to_add {
            let output_config = data.state.config.output_for(&name).cloned();
            if output_config.as_ref().is_some_and(|c| !c.enable) {
                log::info!("{name} is disabled by configuration");
                continue;
            }

            // `resources` is handed down rather than re-read in free_crtc: it is
            // the same ioctl this function already made, and the whole point of
            // the probe filtering above is not to make DRM round trips per
            // connector on the thread that also serves input and the greeter.
            match self.add_output(&info, &name, output_config.as_ref(), &resources, data) {
                Ok(()) => log::info!("{name} is up"),
                Err(e) => log::error!("bringing up {name}: {e}"),
            }
        }

        // Ranks are recomputed here, which is what makes unplugging the primary
        // output promote the next one and move the greeter's login form.
        let outputs: Vec<Output> = self
            .device
            .as_ref()
            .map(|d| d.outputs.values().map(|h| h.output.clone()).collect())
            .unwrap_or_default();

        data.state.set_outputs(outputs);
    }

    fn add_output(
        &mut self,
        info: &connector::Info,
        name: &str,
        output_config: Option<&config::Output>,
        resources: &ResourceHandles,
        data: &mut LoopData,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let device = self.device.as_mut().ok_or("no device")?;

        let mode = pick_mode(info, output_config.and_then(|c| c.mode))
            .ok_or("connector reports no usable mode")?;

        let crtc = free_crtc(device, resources, info).ok_or("no free crtc for this connector")?;

        let (physical_width, physical_height) = info.size().unwrap_or((0, 0));
        let output = Output::new(
            name.to_owned(),
            PhysicalProperties {
                size: (physical_width as i32, physical_height as i32).into(),
                subpixel: Subpixel::Unknown,
                make: "Unknown".to_owned(),
                model: info.interface().as_str().to_owned(),
            },
        );
        let wl_mode = OutputMode::from(mode);
        let scale = output_config.and_then(|c| c.scale).unwrap_or(1.0);
        let transform = output_config
            .map(|c| transform_of(c.transform))
            .unwrap_or(smithay::utils::Transform::Normal);

        output.change_current_state(
            Some(wl_mode),
            Some(transform),
            Some(Scale::Fractional(scale)),
            Some((0, 0).into()),
        );
        output.set_preferred(wl_mode);

        let elements: DrmOutputRenderElements<GlesRenderer, WdmElement<GlesRenderer>> =
            DrmOutputRenderElements::default();

        let compositor = device.output_manager.initialize_output(
            crtc,
            mode,
            &[info.handle()],
            &output,
            None,
            &mut device.renderer,
            &elements,
        )?;

        // Last, and deliberately: the `GlobalId` is only reachable from the
        // `Head` this builds, so anything fallible between creating the global
        // and storing it would leave a `wl_output` nothing can ever withdraw.
        // scan_connectors logs a failure here and carries on, so a connector
        // that fails to initialise every rescan would otherwise hand the greeter
        // one more bindable output each time. Advertising it now also means the
        // first bind sees the mode, scale and transform set above rather than
        // the defaults.
        let global = output.create_global::<Wdm>(&data.state.display);

        device.outputs.insert(
            crtc,
            Head {
                compositor,
                output,
                global,
                connector: info.handle(),
            },
        );

        Ok(())
    }

    /// Act on everything the event sources queued.
    fn drain_requests(&mut self, data: &mut LoopData, loop_handle: &LoopHandle<'static, LoopData>) {
        // udev emits Changed in bursts while a cable settles, and each rescan
        // force-probes every connector — a blocking DDC round trip per
        // connector, on the thread that also serves input and the greeter.
        // Coalescing keeps one burst to one probe.
        let mut rescan = false;

        // Taken rather than drained in place, because the arms below need `data`
        // mutably — `open_device` in particular. The emptied buffer is handed
        // back at the end so its capacity survives: `take` alone leaves the
        // queue at capacity 0, so the next `request` allocates and this frees,
        // once per pass forever.
        let mut requests = std::mem::take(&mut data.state.requests);

        for request in requests.drain(..) {
            match request {
                Request::SwitchVt(vt) => {
                    log::info!("switching to vt {vt}");
                    if let Err(e) = self.session.change_vt(vt) {
                        // The chord is the documented way out of a machine
                        // whose login screen is unusable, so it must not be
                        // only as reliable as the session layer. libseat can
                        // refuse — a wedged logind, a session it no longer
                        // believes is active — and the user pressing it has
                        // already run out of other options. The kernel's own
                        // VT_ACTIVATE goes through the same handshake libseat
                        // would have driven, so the seat still learns it is
                        // being switched away from.
                        log::error!(
                            "switching to vt {vt} through the seat: {e}; trying the console directly"
                        );
                        activate_vt(vt as u32, false);
                    }
                }

                Request::SessionActive(active) => {
                    self.active = active;
                    if active {
                        log::info!("seat activated");
                        if let Err(()) = self.libinput.resume() {
                            // Without input there is no way to type a password
                            // and no way to use the VT chord that is the
                            // documented escape hatch, so this must not be silent.
                            log::error!("resuming input after vt switch failed");
                        }

                        if let Some(device) = &mut self.device {
                            // `true` so smithay resets the device state: whatever
                            // held the VT may have left conflicting CRTC and
                            // connector routing, and with `false` every
                            // subsequent atomic commit fails and the screen
                            // stays black with only the journal to say why.
                            if let Err(e) = device.output_manager.activate(true) {
                                log::error!("reactivating the drm device: {e}");
                            }
                            // Whatever had the VT drew over the framebuffers, so
                            // damage tracking from before the switch describes a
                            // screen that no longer exists. Resetting the buffers
                            // forces the next frame to be a full redraw instead of
                            // an incremental one against someone else's pixels.
                            for head in device.outputs.values() {
                                head.compositor.reset_buffers();
                            }
                        }

                        data.state.configure_layers();
                    } else {
                        log::info!("seat paused");
                        self.libinput.suspend();
                        if let Some(device) = &mut self.device {
                            device.output_manager.pause();
                        }
                    }
                }

                Request::SeatLost => {
                    self.active = false;
                    self.start_over = Some(StartOver::SeatLost);
                }

                Request::RescanConnectors => rescan = true,

                Request::DeviceAdded(path) => {
                    if self.device.is_none() && is_card(&path) {
                        log::info!("gpu {} appeared", path.display());
                        if let Err(e) = self.open_device(&path, loop_handle, data) {
                            // Its driver may have been loaded from another console, and
                            // while that is in front the seat opens nothing. Nobody
                            // would tell of this device again.
                            log::error!("opening {}: {e}", path.display());
                            self.start_over = Some(StartOver::GpuBusy);
                        } else if self.has_outputs()
                            && matches!(self.start_over, Some(StartOver::GpuBusy))
                        {
                            // Another one that came with it can be used.
                            self.start_over = None;
                        }
                        // A greeter that began with no GPU, or with another, may never
                        // paint on this one: the WebKit one stays grey. Queued, so that a
                        // login that is through already goes first. Starting over brings a
                        // new greeter as well.
                        if self.device.is_some() {
                            forgive_greeter(data);
                            if self.start_over.is_none() {
                                data.state
                                    .queue_action(Action::RestartGreeter { error: None });
                            }
                        }
                    }
                }

                Request::DeviceRemoved(device_id) => {
                    if self
                        .device
                        .as_ref()
                        .is_some_and(|d| d.device_id == device_id)
                    {
                        // Nothing can be drawn until another GPU appears, but the
                        // greeter and the session list are still valid, so wdm
                        // keeps running rather than exiting.
                        log::error!("the gpu wdm was using was removed");
                        self.close_device(loop_handle, data);
                    }
                }

                Request::VBlank(crtc) => {
                    if let Some(device) = &mut self.device
                        && let Some(head) = device.outputs.get_mut(&crtc)
                        && let Err(e) = head.compositor.frame_submitted()
                    {
                        log::error!("frame submitted: {e}");
                    }
                }
            }
        }

        // Only if nothing was queued while this ran: an arm above may have
        // pushed a request, and that queue is the live one.
        if data.state.requests.is_empty() {
            data.state.requests = requests;
        }

        if rescan {
            self.scan_connectors(data);
        }
    }

    /// Draw every output that needs it.
    ///
    /// Returns whether anything was actually committed, which is what [`pump`]
    /// uses to decide how long to wait before coming round again.
    fn render(&mut self, data: &mut LoopData) -> bool {
        let Some(device) = &mut self.device else {
            return false;
        };

        let give_up = data.state.give_up_reason.as_deref();
        let mut drew = false;

        // Iterated in place rather than through a Vec of CRTC handles: this runs
        // on every 16ms tick, and the borrow checker only needed convincing that
        // `outputs`, `renderer` and `error_screen` are disjoint fields.
        for head in device.outputs.values_mut() {
            // Cloned because `render_frame` borrows `head.compositor` for as
            // long as its result lives, and the error logs below want the name.
            // `Output` is an Arc inside, so this is not a real copy.
            let output = head.output.clone();

            let elements: Vec<WdmElement<GlesRenderer>> = match give_up {
                // Once wdm has given up there is no greeter to draw, so the
                // error screen is composited instead. Drawing nothing here would
                // leave a flat colour with no explanation, which is exactly the
                // failure the give-up path exists to avoid.
                Some(reason) => {
                    let size = output
                        .current_mode()
                        .map(|m| m.size)
                        .unwrap_or_else(|| (640, 480).into());

                    // A raster per size, not one slot keyed on the size: this
                    // runs once per head, so a single slot is thrashed by two
                    // monitors with different modes and rebuilt on every pass.
                    // Sharing one raster between them is not the alternative —
                    // the second would show the text in a box of the wrong size.
                    if device.error_reason != reason {
                        device.error_reason = reason.to_owned();
                        device.error_screens.clear();
                    }

                    let buffer = device
                        .error_screens
                        .entry((size.w, size.h))
                        .or_insert_with(|| crate::render::error_buffer(reason, size));
                    // The size is given explicitly, and in *logical* pixels: the
                    // buffer is rasterised at the physical mode size with a
                    // buffer scale of 1, so leaving this None makes smithay read
                    // the mode size as logical and then multiply it by the
                    // output scale. See render::error_element_size.
                    let logical = crate::render::error_element_size(
                        size,
                        output.current_scale().fractional_scale(),
                    );
                    match MemoryRenderBufferRenderElement::from_buffer(
                        &mut device.renderer,
                        (0.0, 0.0),
                        buffer,
                        None,
                        None,
                        Some(logical),
                        Kind::Unspecified,
                    ) {
                        Ok(element) => vec![WdmElement::Image(element)],
                        Err(e) => {
                            log::error!("building the error screen: {e}");
                            Vec::new()
                        }
                    }
                }
                None => data.state.elements(&mut device.renderer, &output),
            };

            match head.compositor.render_frame(
                &mut device.renderer,
                &elements,
                CLEAR,
                FrameFlags::DEFAULT,
            ) {
                Ok(frame) => {
                    if frame.is_empty {
                        continue;
                    }
                    drew = true;
                    if let Err(e) = head.compositor.queue_frame(()) {
                        log::error!("queueing frame on {}: {e}", output.name());
                    }
                }
                Err(e) => log::error!("rendering {}: {e}", output.name()),
            }
        }

        // Only when something was actually committed: releasing frame callbacks
        // for a frame that was not drawn asks the greeter to render again
        // immediately, which on an idle login screen is a busy loop between two
        // processes.
        if drew {
            data.state
                .send_frames(data.state.uptime().as_millis() as u32);
        }

        drew
    }

    /// Give up the display so a session's compositor can take it.
    ///
    /// Removes every event source first: leaving a libinput or DRM source
    /// registered against a closed device makes calloop spin on a dead fd.
    fn release(&mut self, loop_handle: &LoopHandle<'static, LoopData>, display: &DisplayHandle) {
        if let Some(mut device) = self.device.take() {
            loop_handle.remove(device.drm_token);
            // Each login generation builds fresh Outputs; without withdrawing
            // these the globals accumulate one per connector per login.
            for (_, head) in device.outputs.drain() {
                display.remove_global::<Wdm>(head.global);
            }
            // Dropping the manager and renderer drops the last `DrmDeviceFd`, which
            // is what gives up master.
            drop(device);
        }

        loop_handle.remove(self.input_token);
        loop_handle.remove(self.udev_token);
        loop_handle.remove(self.session_token);

        // libinput holds a clone of the session interface, so it has to go
        // before the session can be released.
        self.libinput.suspend();

        log::info!("released the display");
    }
}

/// Background behind the greeter, used on any pixel it does not cover.
const CLEAR: smithay::backend::renderer::Color32F =
    smithay::backend::renderer::Color32F::new(0.05, 0.05, 0.07, 1.0);

/// Whether a DRM node is one that displays are driven through.
///
/// A GPU has a render node, `renderD128`, as well, which udev tells of on its own and
/// usually first. That one is for drawing only.
fn is_card(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"card"))
}

/// Choose the mode to set on a connector.
///
/// A configured mode wins if the connector actually reports it; otherwise the
/// connector's preferred mode, and failing that the first it lists. Silently
/// falling back matters because a stale mode in the config must not leave a
/// monitor dark.
fn pick_mode(
    info: &connector::Info,
    wanted: Option<config::Mode>,
) -> Option<smithay::reexports::drm::control::Mode> {
    let modes = info.modes();

    let candidates: Vec<ModeCandidate> = modes
        .iter()
        .map(|mode| {
            let (width, height) = mode.size();
            ModeCandidate {
                width,
                height,
                vrefresh: mode.vrefresh(),
                preferred: mode
                    .mode_type()
                    .contains(smithay::reexports::drm::control::ModeTypeFlags::PREFERRED),
            }
        })
        .collect();

    let choice = select_mode(&candidates, wanted)?;

    if choice.fell_back
        && let Some(wanted) = wanted
    {
        log::warn!(
            "{}-{} does not support mode {wanted}, using its preferred mode",
            info.interface().as_str(),
            info.interface_id()
        );
    }

    modes.get(choice.index).copied()
}

/// A candidate mode reduced to the facts selection cares about.
///
/// `drm::control::Mode` only comes from the kernel's connector report, so the
/// selection logic works on this instead — which is what lets it run in a test
/// with no GPU.
#[derive(Debug, Clone, Copy)]
struct ModeCandidate {
    width: u16,
    height: u16,
    /// Whole hertz, as the kernel reports vrefresh.
    vrefresh: u32,
    preferred: bool,
}

/// Which candidate to use, and whether a configured mode had to be abandoned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModeChoice {
    index: usize,
    /// True only when a mode was configured and the connector does not report
    /// it; the caller warns, because silently ignoring configuration is worse
    /// than a fallback the user was told about.
    fell_back: bool,
}

/// The selection behind [`pick_mode`], pure so it is testable.
fn select_mode(modes: &[ModeCandidate], wanted: Option<config::Mode>) -> Option<ModeChoice> {
    if let Some(wanted) = wanted {
        // vrefresh is whole Hz, so compare in millihertz with a one-hertz
        // tolerance — that is what makes a configured 59.94 match a mode the
        // kernel reports as 60. Among modes inside the tolerance the closest
        // wins, so an exact rate is never lost to an earlier near miss.
        let matching = modes
            .iter()
            .enumerate()
            .filter(|(_, mode)| mode.width == wanted.width && mode.height == wanted.height)
            .filter_map(|(index, mode)| match wanted.refresh_mhz {
                None => Some((index, 0)),
                Some(mhz) => {
                    let diff = (mode.vrefresh * 1000).abs_diff(mhz);
                    (diff < 1000).then_some((index, diff))
                }
            })
            .min_by_key(|&(_, diff)| diff);

        if let Some((index, _)) = matching {
            return Some(ModeChoice {
                index,
                fell_back: false,
            });
        }
    }

    let index = modes
        .iter()
        .position(|mode| mode.preferred)
        .or_else(|| (!modes.is_empty()).then_some(0))?;

    Some(ModeChoice {
        index,
        fell_back: wanted.is_some(),
    })
}

/// Find a CRTC this connector can drive that is not already in use.
///
/// `resources` comes from the caller's own `resource_handles()` rather than
/// being re-read here: this runs once per connector being added, and re-reading
/// would be one DRM ioctl per connector on every cable event — exactly the
/// stall `scan_connectors` avoids by not force-probing.
fn free_crtc(
    device: &Device,
    resources: &ResourceHandles,
    info: &connector::Info,
) -> Option<crtc::Handle> {
    let drm = device.output_manager.device();

    for encoder_handle in info.encoders() {
        let Ok(encoder) = drm.get_encoder(*encoder_handle) else {
            continue;
        };
        for crtc in resources.filter_crtcs(encoder.possible_crtcs()) {
            if !device.outputs.contains_key(&crtc) {
                return Some(crtc);
            }
        }
    }

    None
}

fn transform_of(transform: config::Transform) -> smithay::utils::Transform {
    use smithay::utils::Transform as T;
    match transform {
        config::Transform::Normal => T::Normal,
        config::Transform::Rotate90 => T::_90,
        config::Transform::Rotate180 => T::_180,
        config::Transform::Rotate270 => T::_270,
        config::Transform::Flipped => T::Flipped,
        config::Transform::Flipped90 => T::Flipped90,
        config::Transform::Flipped180 => T::Flipped180,
        config::Transform::Flipped270 => T::Flipped270,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: u16, height: u16, vrefresh: u32, preferred: bool) -> ModeCandidate {
        ModeCandidate {
            width,
            height,
            vrefresh,
            preferred,
        }
    }

    fn wanted(width: u16, height: u16, refresh_mhz: Option<u32>) -> Option<config::Mode> {
        Some(config::Mode {
            width,
            height,
            refresh_mhz,
        })
    }

    #[test]
    fn a_render_node_is_no_card() {
        assert!(is_card(Path::new("/dev/dri/card0")));
        assert!(is_card(Path::new("/dev/dri/card12")));
        assert!(!is_card(Path::new("/dev/dri/renderD128")));
        assert!(!is_card(Path::new("/dev/dri/controlD64")));
    }

    #[test]
    fn a_configured_59_94_matches_a_mode_reporting_60() {
        // The defect this guards: comparing millihertz for equality. The kernel
        // reports vrefresh in whole hertz, so 59940 must match a 60.
        let modes = [mode(1920, 1080, 60, true)];

        assert_eq!(
            select_mode(&modes, wanted(1920, 1080, Some(59_940))),
            Some(ModeChoice {
                index: 0,
                fell_back: false
            })
        );
    }

    #[test]
    fn the_closest_refresh_wins_over_an_earlier_near_miss() {
        // Both 59Hz and 60Hz are inside the one-hertz tolerance of 59.94;
        // taking the first within tolerance would pick 59, which is a whole
        // hertz away from what was asked for.
        let modes = [mode(1920, 1080, 59, false), mode(1920, 1080, 60, false)];

        assert_eq!(
            select_mode(&modes, wanted(1920, 1080, Some(59_940))),
            Some(ModeChoice {
                index: 1,
                fell_back: false
            })
        );
    }

    #[test]
    fn a_size_without_a_refresh_takes_the_first_match() {
        let modes = [
            mode(1920, 1080, 144, false),
            mode(1920, 1080, 60, false),
            mode(1280, 720, 60, false),
        ];

        assert_eq!(
            select_mode(&modes, wanted(1920, 1080, None)),
            Some(ModeChoice {
                index: 0,
                fell_back: false
            })
        );
    }

    #[test]
    fn a_missing_configured_mode_falls_back_to_preferred() {
        // A stale mode in the config must not leave the monitor dark, but the
        // caller has to be told so it can warn — that is what fell_back is for.
        let modes = [mode(1920, 1080, 60, false), mode(1280, 720, 60, true)];

        assert_eq!(
            select_mode(&modes, wanted(2560, 1440, None)),
            Some(ModeChoice {
                index: 1,
                fell_back: true
            })
        );
    }

    #[test]
    fn a_refresh_outside_the_tolerance_falls_back_to_preferred() {
        // The realistic config error: the size exists but the rate does not.
        // The size filter passes and the tolerance filter then drops every
        // candidate, which is a different path through select_mode than a size
        // that matches nothing at all — and it must still report fell_back.
        let modes = [mode(1920, 1080, 60, false), mode(1280, 720, 60, true)];

        assert_eq!(
            select_mode(&modes, wanted(1920, 1080, Some(75_000))),
            Some(ModeChoice {
                index: 1,
                fell_back: true
            })
        );
    }

    #[test]
    fn no_preferred_mode_falls_back_to_the_first() {
        let modes = [mode(1024, 768, 60, false), mode(800, 600, 60, false)];

        assert_eq!(
            select_mode(&modes, None),
            Some(ModeChoice {
                index: 0,
                fell_back: false
            })
        );
    }

    #[test]
    fn no_modes_selects_nothing() {
        assert_eq!(select_mode(&[], None), None);
        assert_eq!(select_mode(&[], wanted(1920, 1080, Some(60_000))), None);
    }

    #[test]
    fn every_config_transform_maps_to_its_smithay_counterpart() {
        use smithay::utils::Transform as T;

        // The eight-arm mapping is exactly the kind of table a typo survives in
        // until someone rotates a monitor, so every arm is pinned here.
        let table = [
            (config::Transform::Normal, T::Normal),
            (config::Transform::Rotate90, T::_90),
            (config::Transform::Rotate180, T::_180),
            (config::Transform::Rotate270, T::_270),
            (config::Transform::Flipped, T::Flipped),
            (config::Transform::Flipped90, T::Flipped90),
            (config::Transform::Flipped180, T::Flipped180),
            (config::Transform::Flipped270, T::Flipped270),
        ];

        for (config, expected) in table {
            assert_eq!(transform_of(config), expected, "for {config:?}");
        }
    }
}
