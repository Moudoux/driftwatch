//! The command line. No error may quote a key or the value of a variable, and clap quotes what it doesn't understand.

use std::ffi::OsString;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::{FAILED, output};

#[derive(Parser)]
#[command(
    name = "dw",
    version,
    about = "Runs containers on other machines, through Driftwatch"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run a container on another machine, with folders of this one
    ///
    /// The folders are used live, so dw has to stay until the job is over. It ends with the container's exit code, with 125 if
    /// the job didn't end well, and with 120 if nobody knows how it ended. Ctrl-C cancels the job and waits until it is gone.
    #[command(override_usage = "dw run --on <MACHINE> [OPTIONS] <IMAGE> [COMMAND]...")]
    Run(Box<Run>),
    /// Ask for a job key and store it, for this user only
    ///
    /// The key is made in Driftwatch's web UI. It is asked for without showing it, or read from a pipe. DRIFTWATCH_JOB_KEY and
    /// DRIFTWATCH_JOB_KEY_FILE go before a stored one.
    Login,
}

#[derive(Args)]
pub struct Run {
    /// The machine's id in Driftwatch
    #[arg(long, value_name = "MACHINE")]
    pub on: String,
    /// A folder of this machine and where the container has it. With `:ro`, nothing in it can change
    #[arg(short = 'v', long = "volume", value_name = "FOLDER:PATH[:ro]", value_parser = mount)]
    pub mounts: Vec<Mount>,
    /// An empty folder on the other machine's own disk, deleted with the job
    #[arg(long, value_name = "PATH")]
    pub scratch: Vec<String>,
    /// A variable. Without a value it has the one it has here, which keeps it out of the list of processes
    #[arg(short, long, value_name = "NAME[=VALUE]")]
    pub env: Vec<String>,
    /// Who it runs as, if not as you. `image`: the user that the image names, or root. New files are yours either way
    #[arg(long, value_enum)]
    pub user: Option<User>,
    /// What the container reaches. The internet doesn't include private addresses
    #[arg(long, value_enum, default_value = "internet")]
    pub network: Network,
    /// How many cores it may use, such as 2.5
    #[arg(long, value_parser = cpus)]
    pub cpus: Option<f64>,
    /// How much memory it may use, such as 512m or 4g
    #[arg(long, value_parser = memory)]
    pub memory: Option<u64>,
    /// How long it may run, such as 90s, 30m or 1h30m [default: 24h]
    #[arg(long, value_name = "TIME", value_parser = duration)]
    pub timeout: Option<Duration>,
    /// How long it may wait for its start [default: 1h]
    #[arg(long, value_name = "TIME", value_parser = duration)]
    pub start_within: Option<Duration>,
    /// The folder in the container that the command starts in
    #[arg(short, long, value_name = "PATH")]
    pub workdir: Option<String>,
    /// Don't say what happens to the job, only what goes wrong
    #[arg(short, long)]
    pub quiet: bool,
    /// The image with its tag or digest, then the command. Without one it is the image's own
    // One list, so that everything after the image is the container's, also what looks like an option.
    #[arg(
        required = true,
        trailing_var_arg = true,
        value_name = "IMAGE [COMMAND]"
    )]
    pub image_and_command: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum User {
    Image,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Network {
    Internet,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub folder: String,
    pub target: String,
    pub read_only: bool,
}

pub enum Parsed {
    Command(Command),
    /// Everything is said already.
    Exit(u8),
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Parsed {
    let args: Vec<OsString> = args.into_iter().collect();
    if args.iter().skip(1).any(|a| has_key(&a.to_string_lossy())) {
        output::say(
            "there is a job key in the arguments. Others on this machine can see those, and the shell may have stored them. \
             Revoke the key in Driftwatch, then give a new one to `dw login`, which asks for it",
        );
        return Parsed::Exit(FAILED);
    }
    match Cli::try_parse_from(args) {
        Ok(cli) => Parsed::Command(cli.command),
        Err(e) => {
            let _ = e.print();
            Parsed::Exit(if e.use_stderr() { FAILED } else { 0 })
        }
    }
}

/// Also only a part of one. The word alone isn't one.
fn has_key(arg: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    arg.split("dwjob_")
        .skip(1)
        .any(|rest| rest.chars().take_while(|c| word(*c)).count() >= 8)
}

/// `name=value`, or the name of a variable that `dw` has itself. Errors only have the name.
pub fn variable(
    arg: &str,
    own: impl Fn(&str) -> Option<OsString>,
) -> Result<(String, String), String> {
    let (name, value) = match arg.split_once('=') {
        Some((name, value)) => (name, Some(value.to_string())),
        None => (arg, None),
    };
    if name.is_empty() {
        return Err("a variable in --env has no name".into());
    }
    let value = match value {
        Some(value) => value,
        None => own(name)
            .ok_or_else(|| format!("the variable {name} has no value here"))?
            .into_string()
            .map_err(|_| format!("the variable {name} isn't valid UTF-8"))?,
    };
    Ok((name.into(), value))
}

fn mount(arg: &str) -> Result<Mount, String> {
    let (rest, read_only) = match arg.rsplit_once(':') {
        Some((rest, "ro")) => (rest, true),
        Some((rest, "rw")) => (rest, false),
        _ => (arg, false),
    };
    match rest.rsplit_once(':') {
        Some((folder, target)) if !folder.is_empty() && target.starts_with('/') => Ok(Mount {
            folder: folder.into(),
            target: target.into(),
            read_only,
        }),
        _ => Err(
            "it has to be <folder>:</path/in/the/container>, and :ro if nothing may change".into(),
        ),
    }
}

fn cpus(arg: &str) -> Result<f64, String> {
    arg.parse()
        .ok()
        .filter(|n: &f64| n.is_finite() && *n > 0.0)
        .ok_or_else(|| "it has to be a number above 0".into())
}

/// In MiB.
fn memory(arg: &str) -> Result<u64, String> {
    let units = [("m", 1), ("g", 1024)];
    let lower = arg.to_ascii_lowercase();
    units
        .iter()
        .find_map(|(unit, mib)| Some((lower.strip_suffix(unit)?, mib)))
        .and_then(|(n, mib)| n.parse::<u64>().ok()?.checked_mul(*mib))
        .filter(|n| *n > 0)
        // Docker takes a number alone for bytes.
        .ok_or_else(|| "it has to be a whole number with m or g, such as 512m or 4g".into())
}

fn duration(arg: &str) -> Result<Duration, String> {
    let wrong = || "it has to be a time with its unit, such as 90s, 30m, 1h30m or 2d".to_string();
    let (mut total, mut number) = (0u64, String::new());
    for c in arg.chars() {
        let unit = match c {
            '0'..='9' => {
                number.push(c);
                continue;
            }
            's' => 1,
            'm' => 60,
            'h' => 60 * 60,
            'd' => 24 * 60 * 60,
            _ => return Err(wrong()),
        };
        let n: u64 = std::mem::take(&mut number).parse().map_err(|_| wrong())?;
        let more = n.checked_mul(unit).ok_or_else(wrong)?;
        total = total.checked_add(more).ok_or_else(wrong)?;
    }
    if total == 0 || !number.is_empty() {
        return Err(wrong());
    }
    Ok(Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Run {
        match Cli::try_parse_from([&["dw", "run"], args].concat()) {
            Ok(Cli {
                command: Command::Run(run),
            }) => *run,
            Ok(_) => panic!("another command"),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn everything_after_the_image_is_the_containers() {
        let job = run(&[
            "--on", "desktop", "-v", "a:/a", "image", "cmd", "-v", "--on", "x", "--", "--help",
        ]);
        let all = ["image", "cmd", "-v", "--on", "x", "--", "--help"];
        assert_eq!(job.image_and_command, all);
        assert_eq!(job.mounts.len(), 1);
        let job = run(&["--on", "desktop", "image", "--help"]);
        assert_eq!(job.image_and_command, ["image", "--help"]);
        for bad in [
            &["--on", "desktop"][..],
            &["--on", "desktop", "--new", "image"],
            &["image"],
        ] {
            assert!(Cli::try_parse_from([&["dw", "run"], bad].concat()).is_err());
        }
    }

    #[test]
    fn mounts() {
        let ok = |arg: &str, folder: &str, target: &str, read_only| {
            let expected = Mount {
                folder: folder.into(),
                target: target.into(),
                read_only,
            };
            assert_eq!(mount(arg), Ok(expected), "{arg}");
        };
        ok("./videos:/data", "./videos", "/data", false);
        ok("videos:/data:ro", "videos", "/data", true);
        ok("/a b:/data:rw", "/a b", "/data", false);
        ok("/a:b:/data", "/a:b", "/data", false);
        for bad in [
            "",
            "/data",
            ":/data",
            "a:",
            "a:data",
            "a:/data:z",
            "a:ro",
            ":ro",
        ] {
            assert!(mount(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn times_and_sizes() {
        let secs = |arg| duration(arg).map(|d| d.as_secs());
        assert_eq!(secs("90s"), Ok(90));
        assert_eq!(secs("1h30m"), Ok(5400));
        assert_eq!(secs("2d"), Ok(172_800));
        for bad in [
            "",
            "90",
            "s",
            "0s",
            "1h30",
            "-1s",
            "1.5h",
            "1w",
            "99999999999999999999s",
            "999999999999999999d",
        ] {
            assert!(duration(bad).is_err(), "{bad}");
        }
        assert_eq!(memory("512m"), Ok(512));
        assert_eq!(memory("4G"), Ok(4096));
        for bad in [
            "",
            "512",
            "m",
            "0g",
            "1.5g",
            "-1g",
            "4gb",
            "99999999999999999999g",
            "18446744073709551615g",
        ] {
            assert!(memory(bad).is_err(), "{bad}");
        }
        assert_eq!(cpus("2.5"), Ok(2.5));
        for bad in ["", "0", "-1", "inf", "NaN", "two"] {
            assert!(cpus(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn variables() {
        let own = |name: &str| (name == "HERE").then(|| "own".into());
        let is = |name: &str, value: &str| Ok((name.to_string(), value.to_string()));
        assert_eq!(variable("A=b=c", own), is("A", "b=c"));
        assert_eq!(variable("A=", own), is("A", ""));
        assert_eq!(variable("HERE", own), is("HERE", "own"));
        assert!(variable("GONE", own).unwrap_err().contains("GONE"));
        assert!(!variable("=hunter2", own).unwrap_err().contains("hunter2"));
    }

    #[test]
    fn keys_are_found_anywhere() {
        assert!(has_key("dwjob_AbCd-_1234"));
        assert!(has_key("--key=dwjob_AbCd12345"));
        assert!(has_key("dwjob_ dwjob_AbCd12345"));
        assert!(!has_key("dwjob_"));
        assert!(!has_key("grep dwjob_ files"));
    }
}
