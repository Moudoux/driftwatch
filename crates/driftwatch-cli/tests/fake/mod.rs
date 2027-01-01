//! A Driftwatch that says what a test wants, over plain HTTP on this machine, and the real `dw` in front of it.
#![allow(dead_code)] // each test file uses another part

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use driftwatch_proto::key::JobKey;
use driftwatch_proto::{FromSubmitter, LogStream, Secret, State, ToSubmitter, parse, to_line};
use rustix::process::{Pid, Signal, kill_process};

pub const TOKEN: &str = "the-token-of-the-job";
pub const VALUE: &str = "hunter2-the-value";
const LONG: Duration = Duration::from_secs(20);

/// One connection, after its request.
pub struct Conn {
    pub path: String,
    pub head: String,
    io: BufReader<TcpStream>,
}

impl Conn {
    pub fn answer(&mut self, status: &str, body: &str) {
        let length = body.len();
        let head = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\n\r\n{body}");
        let _ = self.io.get_mut().write_all(head.as_bytes());
    }

    pub fn upgrade(&mut self) {
        let head = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: driftwatch-job/1\r\n\r\n";
        self.io.get_mut().write_all(head.as_bytes()).unwrap();
    }

    /// `dw` may be gone.
    pub fn say(&mut self, message: &ToSubmitter) {
        let _ = self.io.get_mut().write_all(to_line(message).as_bytes());
    }

    /// The next message that isn't a ping. `None` once `dw` has closed the connection.
    pub fn hear(&mut self) -> Option<FromSubmitter> {
        loop {
            let mut line = vec![];
            if self.io.read_until(b'\n', &mut line).ok()? == 0 {
                return None;
            }
            match parse(&line).unwrap() {
                None | Some(FromSubmitter::Ping) => {}
                message => return message,
            }
        }
    }

    /// Takes the job that is submitted.
    pub fn accept(&mut self) -> FromSubmitter {
        self.upgrade();
        let job = self.hear().expect("nothing was submitted");
        self.say(&ToSubmitter::Accepted {
            job: "job1".into(),
            token: Secret(TOKEN.into()),
        });
        job
    }

    pub fn state(&mut self, state: State) {
        self.say(&ToSubmitter::State {
            state,
            detail: None,
        });
    }

    pub fn log(&mut self, stream: LogStream, text: &str) {
        self.say(&ToSubmitter::Log {
            stream,
            at: "2027-01-01T00:00:00Z".into(),
            text: text.into(),
        });
    }

    pub fn exit(&mut self, state: State, code: Option<i64>) {
        self.say(&ToSubmitter::Exit {
            state,
            code,
            reason: None,
            message: None,
            log_incomplete: false,
        });
    }
}

impl Drop for Conn {
    /// Closing a socket with a ping left in it would be a reset, which takes away what `dw` hasn't read yet.
    fn drop(&mut self) {
        let tcp = self.io.get_ref();
        let _ = tcp.shutdown(Shutdown::Write);
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = std::io::copy(&mut self.io, &mut std::io::sink());
    }
}

/// Serves one connection after the other, each with what the test gives for it. Later ones are refused.
pub struct Fake {
    pub key: String,
    pub home: Home,
}

impl Fake {
    pub fn new(serve: impl Fn(usize, Conn) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let key = JobKey {
            secret: [0x5a; 32],
            ca: None,
            lan: Some(at),
            url: format!("http://localhost:{}", at.port()),
        };
        std::thread::spawn(move || {
            for (n, tcp) in listener.incoming().enumerate() {
                let mut io = BufReader::new(tcp.unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if io.read_line(&mut head).unwrap_or(0) == 0 {
                        break;
                    }
                }
                let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                serve(n, Conn { path, head, io });
            }
        });
        Self {
            key: key.encode(),
            home: Home::new(),
        }
    }

    /// `dw` with the key in its environment, and nothing else of this process's own settings.
    pub fn dw(&self, args: &[&str]) -> Command {
        let mut dw = self.home.dw(args);
        dw.env("DRIFTWATCH_JOB_KEY", &self.key);
        dw
    }

    /// Runs it to its end, and looks for secrets in what it said.
    pub fn end(&self, dw: Command) -> Ended {
        self.check(Running::start(dw).end())
    }

    pub fn check(&self, ended: Ended) -> Ended {
        no_secrets(&self.key, &ended.out);
        no_secrets(&self.key, &ended.err);
        ended
    }
}

/// Neither the whole key nor a part of it, nor any other secret.
pub fn no_secrets(key: &str, said: &str) {
    for part in key.as_bytes().windows(12).skip(6) {
        let part = std::str::from_utf8(part).unwrap();
        assert!(!said.contains(part), "the key was shown: {said}");
    }
    for secret in [TOKEN, VALUE, "the-export-path"] {
        assert!(!said.contains(secret), "{secret} was shown: {said}");
    }
}

/// A home directory of its own, deleted afterwards.
pub struct Home(pub PathBuf);

impl Home {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "dw-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(path.join("files")).unwrap();
        Self(path)
    }

    pub fn stored(&self) -> PathBuf {
        self.0.join(".config/driftwatch/job-key")
    }

    pub fn dw(&self, args: &[&str]) -> Command {
        // A shell ignores some signals in what it runs in the background, and `dw` respects that. The tests don't want it.
        let mut dw = Command::new("/usr/bin/env");
        dw.args(["--default-signal=INT,TERM,HUP", env!("CARGO_BIN_EXE_dw")]);
        dw.args(args)
            .env_clear()
            .env("HOME", &self.0)
            .current_dir(&self.0);
        dw.stdin(Stdio::null());
        dw
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct Ended {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// Killed if the test fails.
pub struct Running(Child);

impl Running {
    pub fn start(mut dw: Command) -> Self {
        Self(
            dw.stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    pub fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.0), signal).unwrap();
    }

    pub fn close_stdout(&mut self) {
        self.0.stdout.take();
    }

    /// Reads stderr up to a line with this in it.
    pub fn until(&mut self, text: &str) {
        let mut said = vec![];
        let err = self.0.stderr.as_mut().unwrap();
        while !String::from_utf8_lossy(&said).contains(text) {
            let mut byte = [0];
            assert_eq!(
                err.read(&mut byte).unwrap(),
                1,
                "{}",
                String::from_utf8_lossy(&said)
            );
            said.push(byte[0]);
        }
    }

    pub fn is_there(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    /// Without reading anything.
    pub fn code(&mut self) -> i32 {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.code().expect("it was killed");
            }
            assert!(start.elapsed() < LONG, "it doesn't end");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn end(mut self) -> Ended {
        let read = |from: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut all = vec![];
                if let Some(mut from) = from {
                    let _ = from.read_to_end(&mut all);
                }
                String::from_utf8(all).unwrap()
            })
        };
        let out = read(self.0.stdout.take().map(|o| Box::new(o) as _));
        let err = read(self.0.stderr.take().map(|e| Box::new(e) as _));
        let code = self.code();
        Ended {
            code,
            out: out.join().unwrap(),
            err: err.join().unwrap(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
