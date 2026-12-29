//! The seat, through libseat, and what to do when whoever hands it out goes away.
//!
//! smithay has this too, as `LibSeatSession`, and wdm used it. It unwraps every answer of
//! libseat, though, and libseat has one that is no bug of anybody's: seatd was restarted, as a
//! package upgrade or an administrator does, and the connection to it is gone. That took wdm down
//! with a panic, and with it the login screen, until systemd started another. Here it is an
//! event, [`Event::Lost`], after which the seat can be opened anew.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::rc::{Rc, Weak};

use libseat::{Seat, SeatEvent};
use smithay::backend::session::{AsErrno, Session};
use smithay::reexports::calloop::channel::{self, Channel};
use smithay::reexports::calloop::{
    self, EventSource, Interest, Mode, Poll, PostAction, Readiness, Token, TokenFactory,
};
use smithay::reexports::rustix::fs::OFlags;

/// What happens to a seat that is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Its devices may be used.
    Activated,
    /// Another VT is in front.
    Paused,
    /// The connection is gone, and every device with it. Nothing comes after this.
    Lost,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("opening the seat: {0}")]
    Open(std::io::Error),
    #[error("opening a device: {0}")]
    OpenDevice(std::io::Error),
    #[error("closing a device: {0}")]
    CloseDevice(std::io::Error),
    #[error("switching the vt: {0}")]
    ChangeVt(std::io::Error),
    #[error("the seat is closed")]
    Closed,
}

impl AsErrno for Error {
    fn as_errno(&self) -> Option<i32> {
        match self {
            Self::Open(e) | Self::OpenDevice(e) | Self::CloseDevice(e) | Self::ChangeVt(e) => {
                e.raw_os_error()
            }
            Self::Closed => None,
        }
    }
}

fn io_error(e: impl Into<i32>) -> std::io::Error {
    std::io::Error::from_raw_os_error(e.into())
}

fn is_passing(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
    )
}

/// Whether the other end of `connection` is closed.
///
/// libseat does not always tell. It fails to dispatch once something else, such as closing a
/// device, has failed on the connection. Until then it says that there was nothing to do, every
/// time, while the connection stays ready to be read: the login screen would be dead and wdm
/// busy. (0.9.2 and 0.9.3 both.)
fn hung_up(connection: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: connection.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: one `pollfd`, which outlives the call, and a descriptor that is open.
    let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
    ready > 0 && poll.revents & (libc::POLLHUP | libc::POLLERR) != 0
}

#[derive(Debug)]
struct Inner {
    seat: RefCell<Seat>,
    active: std::cell::Cell<bool>,
    /// By file descriptor, because that is what is handed back.
    devices: RefCell<HashMap<RawFd, libseat::Device>>,
    /// A descriptor of our own for the connection. libseat gives its out only while the
    /// connection works, and the event loop has to be told which one to forget afterwards too.
    connection: OwnedFd,
}

/// Opens devices on the seat for as long as its [`Notifier`] is in the event loop.
#[derive(Debug, Clone)]
pub struct SeatSession {
    inner: Weak<Inner>,
    name: String,
}

/// Holds the seat, and tells what happens to it.
#[derive(Debug)]
pub struct Notifier {
    inner: Rc<Inner>,
    events: Channel<SeatEvent>,
    token: Option<Token>,
}

/// Take the seat.
pub fn open() -> Result<(SeatSession, Notifier), Error> {
    let (tx, events) = channel::channel();
    let mut seat = Seat::open(move |_, event| {
        // The other end goes only together with the seat that calls this.
        let _ = tx.send(event);
    })
    .map_err(|e| Error::Open(io_error(e)))?;

    let name = seat.name().to_owned();
    // It may be active right away.
    seat.dispatch(0).map_err(|e| Error::Open(io_error(e)))?;
    let mut active = false;
    while let Ok(event) = events.try_recv() {
        active = matches!(event, SeatEvent::Enable);
        if !active {
            seat.disable().map_err(|e| Error::Open(io_error(e)))?;
        }
    }
    let connection = seat
        .get_fd()
        .map_err(|e| Error::Open(io_error(e)))?
        .try_clone_to_owned()
        .map_err(Error::Open)?;

    let inner = Rc::new(Inner {
        seat: RefCell::new(seat),
        active: std::cell::Cell::new(active),
        devices: RefCell::default(),
        connection,
    });
    let session = SeatSession {
        inner: Rc::downgrade(&inner),
        name,
    };
    let notifier = Notifier {
        inner,
        events,
        token: None,
    };
    Ok((session, notifier))
}

impl SeatSession {
    /// Whether anybody still hands the seat out at the other end.
    pub fn is_connected(&self) -> bool {
        (self.inner.upgrade()).is_some_and(|it| !hung_up(&it.connection))
    }
}

impl Session for SeatSession {
    type Error = Error;

    fn open(&mut self, path: &Path, _flags: OFlags) -> Result<OwnedFd, Error> {
        let inner = self.inner.upgrade().ok_or(Error::Closed)?;
        let device = inner
            .seat
            .borrow_mut()
            .open_device(&path)
            .map_err(|e| Error::OpenDevice(io_error(e)))?;
        let fd = device.as_fd().as_raw_fd();
        inner.devices.borrow_mut().insert(fd, device);
        // SAFETY: libseat has just opened it for us, and neither `libseat::Device` nor closing
        // that device closes the descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn close(&mut self, fd: OwnedFd) -> Result<(), Error> {
        let inner = self.inner.upgrade().ok_or(Error::Closed)?;
        let device = inner.devices.borrow_mut().remove(&fd.as_raw_fd());
        match device {
            Some(device) => inner
                .seat
                .borrow_mut()
                .close_device(device)
                .map_err(|e| Error::CloseDevice(io_error(e))),
            None => Ok(()),
        }
    }

    fn change_vt(&mut self, vt: i32) -> Result<(), Error> {
        let inner = self.inner.upgrade().ok_or(Error::Closed)?;
        let switched = inner.seat.borrow_mut().switch_session(vt);
        switched.map_err(|e| Error::ChangeVt(io_error(e)))
    }

    fn is_active(&self) -> bool {
        self.inner.upgrade().is_some_and(|it| it.active.get())
    }

    fn seat(&self) -> String {
        self.name.clone()
    }
}

impl EventSource for Notifier {
    type Event = Event;
    type Metadata = ();
    type Ret = ();
    type Error = channel::ChannelError;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Event, &mut ()),
    {
        let mut lost = None;
        if Some(token) == self.token {
            // What it has to say comes through `events`.
            let dispatched = self.inner.seat.borrow_mut().dispatch(0);
            lost = match dispatched.map_err(io_error) {
                Err(e) if !is_passing(&e) => Some(e),
                _ => {
                    hung_up(&self.inner.connection).then(|| std::io::ErrorKind::NotConnected.into())
                }
            };
        } else {
            let inner = &self.inner;
            self.events
                .process_events(readiness, token, |event, ()| match event {
                    channel::Event::Msg(SeatEvent::Enable) => {
                        inner.active.set(true);
                        callback(Event::Activated, &mut ());
                    }
                    channel::Event::Msg(SeatEvent::Disable) => {
                        inner.active.set(false);
                        callback(Event::Paused, &mut ());
                        let agreed = inner.seat.borrow_mut().disable();
                        if let Err(e) = agreed.map_err(io_error)
                            && !is_passing(&e)
                        {
                            lost = Some(e);
                        }
                    }
                    // The sender is held by the seat, which `inner` holds.
                    channel::Event::Closed => {}
                })?;
        }

        let Some(e) = lost else {
            return Ok(PostAction::Continue);
        };
        log::warn!("the connection to the seat is gone: {e}");
        self.inner.active.set(false);
        callback(Event::Lost, &mut ());
        // It would be ready for ever.
        Ok(PostAction::Disable)
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.events.register(poll, factory)?;
        let token = factory.token();
        self.token = Some(token);
        // SAFETY: `connection` stays open for as long as `inner`, which this holds, and calloop
        // unregisters a source before it drops it.
        unsafe { poll.register(&self.inner.connection, Interest::READ, Mode::Level, token) }
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.events.reregister(poll, factory)?;
        let token = factory.token();
        self.token = Some(token);
        poll.reregister(&self.inner.connection, Interest::READ, Mode::Level, token)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        // Done already when the seat was lost, and calloop asks again on removal.
        if self.token.take().is_none() {
            return Ok(());
        }
        self.events.unregister(poll)?;
        poll.unregister(&self.inner.connection)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    use smithay::reexports::calloop::EventLoop;

    use super::*;

    /// Opcodes of seatd's protocol. What it answers has the highest bit set.
    const OPEN_SEAT: u16 = 1;
    const CLOSE_SEAT: u16 = 2;
    const DISABLE_SEAT: u16 = 5;
    const ENABLE_SEAT: u16 = 6;
    const PING: u16 = 7;
    const SEAT_DISABLED: u16 = 9;
    const ANSWER: u16 = 1 << 15;

    fn send(to: &mut UnixStream, opcode: u16, body: &[u8]) {
        let size = u16::try_from(body.len()).unwrap();
        let mut message = [opcode.to_ne_bytes(), size.to_ne_bytes()].concat();
        message.extend_from_slice(body);
        to.write_all(&message).unwrap();
    }

    fn receive(from: &mut UnixStream) -> Option<u16> {
        let mut header = [0; 4];
        from.read_exact(&mut header).ok()?;
        let size = u16::from_ne_bytes([header[2], header[3]]);
        from.read_exact(&mut vec![0; usize::from(size)]).ok()?;
        Some(u16::from_ne_bytes([header[0], header[1]]))
    }

    /// A seatd with one client, which it hands the seat.
    fn hand_out(listener: &UnixListener) -> UnixStream {
        let (mut client, _) = listener.accept().unwrap();
        assert_eq!(receive(&mut client), Some(OPEN_SEAT));
        let name = b"seat0\0";
        let mut body = u16::try_from(name.len()).unwrap().to_ne_bytes().to_vec();
        body.extend_from_slice(name);
        send(&mut client, ANSWER | OPEN_SEAT, &body);
        client
    }

    fn events_of(
        event_loop: &mut EventLoop<'static, Vec<Event>>,
        passes: usize,
        until: impl Fn(&[Event]) -> bool,
    ) -> Vec<Event> {
        let mut seen = Vec::new();
        for _ in 0..passes {
            event_loop
                .dispatch(Some(Duration::from_millis(50)), &mut seen)
                .expect("the loop goes on");
            if until(&seen) {
                break;
            }
        }
        seen
    }

    /// seatd is restarted: that is told, once, and the next one hands the seat out again.
    ///
    /// libseat takes the socket from the environment, which belongs to all tests of a process, so
    /// this runs in one of its own.
    #[test]
    fn a_seatd_that_goes_away_is_an_event_and_not_the_end() {
        const NAME: &str =
            "backend::seat::tests::a_seatd_that_goes_away_is_an_event_and_not_the_end";
        const INSIDE: &str = "WDM_TEST_SEATD";
        let Some(socket) = std::env::var_os(INSIDE) else {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("seatd.sock");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--nocapture"])
                .env(INSIDE, &socket)
                .env("SEATD_SOCK", &socket)
                .env("LIBSEAT_BACKEND", "seatd")
                .status()
                .unwrap();
            assert!(status.success());
            assert!(dir.path().join("ran").exists(), "NAME is no test");
            return;
        };

        let mut event_loop = EventLoop::<Vec<Event>>::try_new().unwrap();
        let socket = Path::new(&socket);
        std::fs::write(socket.with_file_name("ran"), "").unwrap();
        // libseat tells only if it has noticed by itself, which a request makes it do.
        for has_noticed in [false, true] {
            let listener = UnixListener::bind(socket).unwrap();
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            let seatd = std::thread::spawn(move || {
                let mut client = hand_out(&listener);
                send(&mut client, ANSWER | ENABLE_SEAT, &[]);
                stopped.recv().unwrap();
            });
            let (session, notifier) = open().unwrap();
            assert_eq!(session.seat(), "seat0");
            let handle = event_loop.handle();
            let token = handle
                .insert_source(notifier, |event, (), seen| seen.push(event))
                .unwrap();

            stop.send(()).unwrap();
            seatd.join().unwrap();
            std::fs::remove_file(socket).unwrap();
            assert!(!session.is_connected());
            if has_noticed {
                assert!(session.clone().change_vt(1).is_err());
            }
            let seen = events_of(&mut event_loop, 100, |seen| seen.contains(&Event::Lost));
            assert_eq!(seen.last(), Some(&Event::Lost), "{seen:?}");
            assert!(!session.is_active());
            // It is told once, and nothing keeps the loop awake.
            let begun = std::time::Instant::now();
            assert_eq!(events_of(&mut event_loop, 10, |_| false), []);
            assert!(begun.elapsed() > Duration::from_millis(250));
            assert!(open().is_err(), "nobody hands it out");

            handle.remove(token);
            assert!(matches!(session.clone().change_vt(1), Err(Error::Closed)));
        }

        // Another VT comes to the front, which has to be agreed to.
        let listener = UnixListener::bind(socket).unwrap();
        let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
        let seatd = std::thread::spawn(move || {
            let mut client = hand_out(&listener);
            send(&mut client, ANSWER | ENABLE_SEAT, &[]);
            may_go_on.recv().unwrap();
            send(&mut client, ANSWER | DISABLE_SEAT, &[]);
            let mut agreed = false;
            while let Some(request) = receive(&mut client) {
                agreed |= request == DISABLE_SEAT;
                match request {
                    DISABLE_SEAT => send(&mut client, ANSWER | SEAT_DISABLED, &[]),
                    CLOSE_SEAT | PING => send(&mut client, ANSWER | request, &[]),
                    _ => {}
                }
            }
            agreed
        });
        let (session, notifier) = open().unwrap();
        event_loop
            .handle()
            .insert_source(notifier, |event, (), seen| seen.push(event))
            .unwrap();
        events_of(&mut event_loop, 100, |_| session.is_active());
        assert!(session.is_active());
        go_on.send(()).unwrap();
        let seen = events_of(&mut event_loop, 100, |seen| seen.contains(&Event::Paused));
        assert_eq!(seen, [Event::Paused]);
        assert!(!session.is_active());
        drop(event_loop);
        assert!(seatd.join().unwrap(), "it was not agreed to");
    }
}
