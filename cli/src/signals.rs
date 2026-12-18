use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TrySendError, sync_channel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notice {
    First,
    Force,
}

type Handler = Box<dyn FnMut() + Send>;
type OfferResult = Result<(), TrySendError<Notice>>;

fn notice_queue() -> (impl Fn(Notice) -> OfferResult, Receiver<Notice>) {
    // Both presses can arrive before the writer starts.
    let (sender, receiver) = sync_channel::<Notice>(2);
    (move |notice| sender.try_send(notice), receiver)
}

fn dispatch(
    seen_first_press: &AtomicBool,
    cancel_token: &AtomicBool,
    offer: impl FnOnce(Notice) -> OfferResult,
    exit: impl FnOnce(i32),
) {
    // ctrlc runs callbacks serially. Neither press can wait for stderr.
    if !seen_first_press.swap(true, Ordering::SeqCst) {
        cancel_token.store(true, Ordering::SeqCst);
        let _ = offer(Notice::First);
    } else {
        let _ = offer(Notice::Force);
        exit(130);
    }
}

fn write_notices(receiver: Receiver<Notice>, writer: &mut impl Write) {
    for notice in receiver {
        let result = match notice {
            Notice::First => writeln!(
                writer,
                "\n[!] Cancellation requested. Cleaning up active temporary files... (Press Ctrl+C again to force exit)"
            ),
            Notice::Force => writeln!(writer, "\n[!] Force exiting immediately."),
        };
        if result.is_err() {
            break;
        }
    }
}

fn install(
    cancel_token: Arc<AtomicBool>,
    register: impl FnOnce(Handler) -> anyhow::Result<()>,
    start: impl FnOnce(Receiver<Notice>) -> io::Result<()>,
    exit: impl Fn(i32) + Send + 'static,
) -> anyhow::Result<()> {
    let (offer, receiver) = notice_queue();
    let seen_first_press = AtomicBool::new(false);
    register(Box::new(move || {
        dispatch(&seen_first_press, &cancel_token, &offer, &exit);
    }))?;
    // Printing is optional. A failed spawn drops the receiver and leaves the handler active.
    let _ = start(receiver);
    Ok(())
}

pub fn setup_signal_handler(cancel_token: Arc<AtomicBool>) -> anyhow::Result<()> {
    install(
        cancel_token,
        |handler| Ok(ctrlc::set_handler(handler)?),
        |receiver| {
            std::thread::Builder::new()
                .spawn(move || write_notices(receiver, &mut io::stderr()))
                .map(drop)
        },
        |code| std::process::exit(code),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use Notice::{First, Force};
    use std::cell::RefCell;
    use std::sync::Mutex;
    use std::sync::mpsc::TryRecvError;

    const FIRST: &[u8] = b"\n[!] Cancellation requested. Cleaning up active temporary files... (Press Ctrl+C again to force exit)\n";
    const FORCE: &[u8] = b"\n[!] Force exiting immediately.\n";

    #[test]
    fn first_press_sets_token_before_offer() {
        let seen = AtomicBool::new(false);
        let token = AtomicBool::new(false);
        let mut offers = Vec::new();
        dispatch(
            &seen,
            &token,
            |notice| {
                assert!(seen.load(Ordering::SeqCst));
                assert!(
                    token.load(Ordering::SeqCst),
                    "cancellation must precede First"
                );
                offers.push(notice);
                Ok(())
            },
            |_| panic!("first press requested exit"),
        );
        assert_eq!(offers, [First]);
        assert!(token.load(Ordering::SeqCst));
    }

    fn check_presses(offer: impl Fn(Notice) -> OfferResult, expected: [OfferResult; 2]) {
        #[derive(Debug, PartialEq)]
        enum Event {
            Offer(Notice, OfferResult),
            Exit(i32),
        }
        use Event::{Exit, Offer};

        let seen = AtomicBool::new(false);
        let token = AtomicBool::new(false);
        let events = RefCell::new(Vec::new());
        let press = || {
            dispatch(
                &seen,
                &token,
                |notice| {
                    assert!(token.load(Ordering::SeqCst));
                    let result = offer(notice);
                    events.borrow_mut().push(Offer(notice, result));
                    result
                },
                |code| {
                    assert!(token.load(Ordering::SeqCst));
                    events.borrow_mut().push(Exit(code));
                },
            );
        };
        press();
        assert_eq!(*events.borrow(), [Offer(First, expected[0])]);
        assert!(token.load(Ordering::SeqCst));
        press();
        assert!(token.load(Ordering::SeqCst));
        assert_eq!(
            events.into_inner(),
            [
                Offer(First, expected[0]),
                Offer(Force, expected[1]),
                Exit(130)
            ]
        );
    }

    fn check_queue(receiver: &Receiver<Notice>, expected: [Notice; 2]) {
        for notice in expected {
            assert_eq!(receiver.try_recv(), Ok(notice));
        }
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn second_press_offers_then_exits() {
        let (offer, receiver) = notice_queue();
        check_presses(&offer, [Ok(()), Ok(())]);
        check_queue(&receiver, [First, Force]);
    }

    #[test]
    fn full_queue_preserves_both_actions() {
        let (offer, receiver) = notice_queue();
        offer(Force).unwrap();
        offer(First).unwrap();
        check_presses(
            &offer,
            [
                Err(TrySendError::Full(First)),
                Err(TrySendError::Full(Force)),
            ],
        );
        check_queue(&receiver, [Force, First]);
    }

    #[test]
    fn disconnected_queue_preserves_both_actions() {
        let (offer, receiver) = notice_queue();
        drop(receiver);
        check_presses(
            offer,
            [
                Err(TrySendError::Disconnected(First)),
                Err(TrySendError::Disconnected(Force)),
            ],
        );
    }

    fn press_registered(handler: &mut Handler, token: &AtomicBool, exits: &Mutex<Vec<i32>>) {
        assert!(!token.load(Ordering::SeqCst));
        handler();
        assert!(token.load(Ordering::SeqCst));
        assert!(exits.lock().unwrap().is_empty());
        handler();
        assert!(token.load(Ordering::SeqCst));
        assert_eq!(*exits.lock().unwrap(), [130]);
    }

    #[test]
    fn worker_start_failure_keeps_handler() {
        let token = Arc::new(AtomicBool::new(false));
        let exits = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&exits);
        let calls = RefCell::new(Vec::new());
        let mut retained = None;
        install(
            Arc::clone(&token),
            |handler| {
                calls.borrow_mut().push("register");
                retained = Some(handler);
                Ok(())
            },
            |receiver| {
                calls.borrow_mut().push("start");
                drop(receiver);
                Err(io::Error::other("worker unavailable"))
            },
            move |code| log.lock().unwrap().push(code),
        )
        .expect("optional worker failure must not fail setup");
        assert_eq!(calls.into_inner(), ["register", "start"]);
        press_registered(&mut retained.unwrap(), &token, &exits);
    }

    #[test]
    fn registration_failure_stops_setup() {
        let mut starts = 0;
        let error = install(
            Arc::new(AtomicBool::new(false)),
            |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "registration denied").into()),
            |_| {
                starts += 1;
                Ok(())
            },
            |_| panic!("unexpected exit"),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "registration denied");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(starts, 0);
    }

    #[test]
    fn press_during_setup_uses_queue() {
        let token = Arc::new(AtomicBool::new(false));
        let exits = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&exits);
        let mut retained = None;
        let mut started = false;
        install(
            Arc::clone(&token),
            |mut handler| {
                press_registered(&mut handler, &token, &exits);
                retained = Some(handler);
                Ok(())
            },
            |receiver| {
                assert_eq!(*exits.lock().unwrap(), [130]);
                check_queue(&receiver, [First, Force]);
                started = true;
                Ok(())
            },
            move |code| log.lock().unwrap().push(code),
        )
        .unwrap();
        assert!(started && retained.is_some());
    }

    fn queued_notices() -> Receiver<Notice> {
        let (offer, receiver) = notice_queue();
        offer(First).unwrap();
        offer(Force).unwrap();
        drop(offer);
        receiver
    }

    #[test]
    fn notices_keep_exact_bytes_and_order() {
        let mut output = [0; 135];
        let mut remaining = output.as_mut_slice();
        write_notices(queued_notices(), &mut remaining);
        assert_eq!(remaining.len(), 1, "expected exactly 134 notice bytes");
        assert_eq!(&output[..102], FIRST);
        assert_eq!(&output[102..134], FORCE);
        let (offer, receiver) = notice_queue();
        drop(offer);
        let mut empty = [0; 1];
        let mut remaining = empty.as_mut_slice();
        write_notices(receiver, &mut remaining);
        assert_eq!(remaining.len(), 1);
    }

    #[derive(Default)]
    struct FailingWriter {
        partial: bool,
        calls: usize,
        accepted: Vec<u8>,
    }

    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            match (self.partial, self.calls) {
                (true, 1) => {
                    assert!(bytes.len() > 10);
                    assert_eq!(bytes, FIRST);
                    self.accepted.extend_from_slice(&bytes[..10]);
                    return Ok(10);
                }
                (true, 2) => assert_eq!(bytes, &FIRST[10..]),
                (false, 1) => assert_eq!(bytes, FIRST),
                _ => panic!("writer called again after failure"),
            }
            Err(io::Error::other("stderr closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("unexpected notice flush")
        }
    }

    #[test]
    fn writer_failure_stops_delivery() {
        let mut writer = FailingWriter::default();
        write_notices(queued_notices(), &mut writer);
        assert_eq!(writer.calls, 1);
        assert!(writer.accepted.is_empty());
    }

    #[test]
    fn partial_write_failure_stops_delivery() {
        let mut writer = FailingWriter {
            partial: true,
            ..Default::default()
        };
        write_notices(queued_notices(), &mut writer);
        assert_eq!(writer.calls, 2);
        assert_eq!(writer.accepted, b"\n[!] Cance");
    }
}
