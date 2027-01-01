//! `dw login`: from a pipe and from a terminal, what it stores, and who may read that.

mod fake;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

use driftwatch_proto::State;
use fake::{Conn, Ended, Fake, Running, no_secrets};
use rustix::process::Signal;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, tcgetattr};

fn about(expired: bool) -> String {
    format!(
        r#"{{"name":"laptop","machines":["desktop"],"expiresAt":1803859200,"expired":{expired}}}"#
    )
}

/// It knows the key, and takes jobs.
fn driftwatch(_: usize, mut conn: Conn) {
    if conn.path == "/api/v1/jobs/key" {
        assert!(
            conn.head
                .to_lowercase()
                .contains("authorization: bearer dwjob_")
        );
        return conn.answer("200 OK", &about(false));
    }
    conn.accept();
    conn.exit(State::Done, Some(0));
}

fn login(fake: &Fake, typed: &str) -> Ended {
    let mut dw = fake.home.dw(&["login"]);
    let (read, mut write) = std::io::pipe().unwrap();
    dw.stdin(read);
    write.write_all(typed.as_bytes()).unwrap();
    drop(write);
    fake.end(dw)
}

#[test]
fn a_key_from_a_pipe_is_stored_for_this_user_only() {
    let fake = Fake::new(driftwatch);
    let ended = login(&fake, &format!("  {}\n", fake.key));
    assert_eq!(ended.code, 0, "{}", ended.err);
    assert_eq!(ended.out, "");
    assert_eq!(
        ended.err,
        "dw: the key \"laptop\" is stored. It is for desktop, until 2027-03-01\n"
    );
    let stored = fake.home.stored();
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        (mode(&stored), mode(stored.parent().unwrap())),
        (0o600, 0o700)
    );
    assert_eq!(fs::read_to_string(&stored).unwrap().trim(), fake.key);
    // Nothing else is left there.
    assert_eq!(fs::read_dir(stored.parent().unwrap()).unwrap().count(), 1);

    let run = ["run", "--on", "desktop", "image"];
    assert_eq!(fake.end(fake.home.dw(&run)).code, 0);

    fs::set_permissions(&stored, fs::Permissions::from_mode(0o640)).unwrap();
    let ended = fake.end(fake.home.dw(&run));
    assert_eq!(ended.code, 125);
    assert!(ended.err.contains("mode 600"), "{}", ended.err);
    // A new one puts that right.
    assert_eq!(login(&fake, &fake.key).code, 0);
    assert_eq!(mode(&stored), 0o600);
}

#[test]
fn keys_that_are_no_good_arent_stored() {
    let expired = Fake::new(|_, mut conn| conn.answer("200 OK", &about(true)));
    let revoked = Fake::new(|_, mut conn| conn.answer("401 Unauthorized", "{}"));
    for (fake, says) in [(&expired, "has expired"), (&revoked, "doesn't accept")] {
        let ended = login(fake, &fake.key);
        assert_eq!(ended.code, 125);
        assert!(ended.err.contains(says), "{}", ended.err);
        assert!(!fake.home.stored().exists());
    }
    for typed in ["", "\n", "hunter2-the-value\n", &revoked.key[..40]] {
        assert_eq!(login(&revoked, typed).code, 125);
        assert!(!revoked.home.stored().exists());
    }
}

#[test]
fn a_key_can_be_stored_while_driftwatch_is_away() {
    let fake = Fake::new(|_, mut conn| conn.answer("502 Bad Gateway", ""));
    let ended = login(&fake, &fake.key);
    assert_eq!(ended.code, 0);
    assert!(ended.err.contains("can't be asked"), "{}", ended.err);
    assert!(fake.home.stored().exists());
}

struct Terminal {
    ours: File,
    theirs: File,
}

impl Terminal {
    fn new() -> Self {
        let ours = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&ours).unwrap();
        unlockpt(&ours).unwrap();
        let name = ptsname(&ours, vec![]).unwrap();
        let theirs = File::options()
            .read(true)
            .write(true)
            .open(name.to_str().unwrap())
            .unwrap();
        Self {
            ours: ours.into(),
            theirs,
        }
    }

    fn shows(&self) -> bool {
        let modes = tcgetattr(&self.theirs).unwrap().local_modes;
        modes.contains(LocalModes::ECHO)
    }

    fn start(&self, fake: &Fake) -> Running {
        let mut dw = fake.home.dw(&["login"]);
        dw.stdin(Stdio::from(self.theirs.try_clone().unwrap()));
        let mut dw = Running::start(dw);
        dw.until("not shown");
        dw
    }

    /// Everything that was on the screen.
    fn screen(mut self) -> String {
        self.theirs.write_all(b"<end>").unwrap();
        let mut all = vec![];
        while !all.ends_with(b"<end>") {
            let mut more = [0; 512];
            let n = self.ours.read(&mut more).unwrap();
            all.extend(&more[..n]);
        }
        String::from_utf8(all).unwrap()
    }
}

#[test]
fn a_key_that_is_typed_isnt_shown() {
    let fake = Fake::new(driftwatch);
    let mut terminal = Terminal::new();
    assert!(terminal.shows());
    let dw = terminal.start(&fake);
    assert!(!terminal.shows());
    let typed = format!("{}\n", fake.key);
    terminal.ours.write_all(typed.as_bytes()).unwrap();
    let ended = fake.check(dw.end());
    assert_eq!(ended.code, 0, "{}", ended.err);
    assert!(terminal.shows());
    let screen = terminal.screen();
    no_secrets(&fake.key, &screen);
    assert_eq!(screen, "\r\n<end>");
    assert!(fake.home.stored().exists());
}

#[test]
fn a_signal_gives_the_terminal_back() {
    let fake = Fake::new(driftwatch);
    let terminal = Terminal::new();
    let dw = terminal.start(&fake);
    assert!(!terminal.shows());
    dw.signal(Signal::INT);
    assert_eq!(dw.end().code, 130);
    assert!(terminal.shows());
    assert!(!fake.home.stored().exists());
}
