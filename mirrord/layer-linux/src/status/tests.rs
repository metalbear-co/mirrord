use core::assert_matches;

use rustix::process::{PidfdFlags, getpid, pidfd_open};

use super::*;

#[test]
fn statuses_round_trip() {
    // The supervisor's end closes at the end of the block.
    let wrapper = {
        let (wrapper, supervisor) = pair().unwrap();

        assert_matches!(wrapper.try_recv(), Err(ChannelError::Socket(Errno::EAGAIN)));
        let pidfd = pidfd_open(getpid(), PidfdFlags::empty()).unwrap();
        supervisor
            .send(&Status::Started { pid: 42 }, Some(pidfd.as_fd()))
            .unwrap();
        supervisor.send(&Status::SessionStarted, None).unwrap();
        supervisor
            .send(
                &Status::Stopped {
                    signal: libc::SIGTSTP,
                },
                None,
            )
            .unwrap();
        supervisor.send(&Status::Continued, None).unwrap();
        supervisor.report_to_user("it broke: badly");
        // The 2-byte characters after the `x` end at odd offsets, so the message is cut before
        // the character that crosses `MAX_MESSAGE`.
        supervisor.report_to_user(&format!("x{}", "é".repeat(MAX_MESSAGE)));
        supervisor
            .send(
                &Status::Signaled {
                    signal: libc::SIGTERM,
                },
                None,
            )
            .unwrap();

        wrapper
    };

    assert_matches!(
        wrapper.recv().unwrap(),
        Some((Status::Started { pid: 42 }, Some(_)))
    );
    assert_matches!(
        wrapper.recv().unwrap(),
        Some((Status::SessionStarted, None))
    );
    assert_matches!(
        wrapper.try_recv().unwrap(),
        Some((
            Status::Stopped {
                signal: libc::SIGTSTP
            },
            None
        ))
    );
    assert_matches!(wrapper.recv().unwrap(), Some((Status::Continued, None)));
    assert_matches!(
        wrapper.recv().unwrap(),
        Some((Status::Message(message), None)) if message == "it broke: badly"
    );
    assert_matches!(
        wrapper.recv().unwrap(),
        Some((Status::Message(message), None)) if message.len() == MAX_MESSAGE - 1
    );
    assert_matches!(
        wrapper.recv().unwrap(),
        Some((
            Status::Signaled {
                signal: libc::SIGTERM
            },
            None
        ))
    );
    assert_matches!(wrapper.recv(), Ok(None));
}

#[test]
fn answers_round_trip() {
    // The wrapper's end closes at the end of the block.
    let supervisor = {
        let (wrapper, supervisor) = pair().unwrap();

        wrapper.send_answer(Answer::Forwarded).unwrap();
        supervisor.recv_answer(Answer::Forwarded).unwrap();

        wrapper.send_answer(Answer::Forwarded).unwrap();
        assert_matches!(
            supervisor.recv_answer(Answer::SessionReported),
            Err(ChannelError::UnexpectedAnswer {
                expected: Answer::SessionReported,
                received: Answer::Forwarded,
            })
        );

        supervisor
    };

    assert_matches!(
        supervisor.recv_answer(Answer::SessionReported),
        Err(ChannelError::Closed)
    );
}
