//! Programs for the tests in `scripts/e2e/jobs`: `driftwatch-lab <command> key=value…`. Not part of the product.

mod docker_api;
mod front;
mod memory;
mod relay;
mod submit;
mod wire;
mod work;

use std::collections::HashMap;

use anyhow::{Context, Result, bail};

pub struct Args(HashMap<String, String>);

impl Args {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(String::as_str)
    }

    pub fn need(&self, k: &str) -> Result<&str> {
        self.get(k).with_context(|| format!("{k}= is missing"))
    }

    pub fn num(&self, k: &str, default: u64) -> Result<u64> {
        self.get(k).map_or(Ok(default), |v| {
            v.parse().with_context(|| format!("{k}={v} isn't a number"))
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut argv = std::env::args().skip(1);
    let command = argv.next().unwrap_or_default();
    // What comes after `--` is the job's.
    let mut ours = vec![];
    for arg in argv.by_ref() {
        if arg == "--" {
            break;
        }
        ours.push(arg);
    }
    let args = Args(
        ours.iter()
            .filter_map(|a| a.split_once('=').map(|(k, v)| (k.into(), v.into())))
            .collect(),
    );
    match command.as_str() {
        "docker-api" => docker_api::run(&args).await,
        "front" => front::run(&args).await,
        "submit" => submit::run(&args, argv.collect()).await,
        "memory" => memory::run(&args, argv.collect()).await,
        "invert" => memory::invert(args.need("from")?, args.need("to")?, args.num("passes", 1)?),
        "scan" => memory::scan(args.need("device")?, args.need("marker")?),
        "relay" => relay::run(&args).await,
        "mmap-write" => work::mmap_write(
            args.need("path")?,
            args.num("size", 64 << 20)? as usize,
            args.num("idle", 0)?,
        ),
        "verify" => work::verify(args.need("path")?, args.num("size", 64 << 20)? as usize),
        "names" => work::names(
            args.need("dir")?,
            args.num("seconds", 30)?,
            args.num("worker", 0)? as u32,
        ),
        "write" => work::big_write(
            args.need("path")?,
            args.num("mib", 1024)?,
            args.num("passes", 1)?,
        ),
        "verify-big" => work::verify_big(
            args.need("path")?,
            args.num("mib", 1024)?,
            args.num("passes", 1)?,
        ),
        "write-order" => work::write_order(args.need("path")?),
        "read" => work::big_read(args.need("path")?),
        "listing" => work::listing(
            args.need("dir")?,
            args.num("count", 5000)? as usize,
            args.num("times", 5)? as u32,
        ),
        "small" => work::small(
            args.need("dir")?,
            args.num("count", 10_000)? as u32,
            args.num("threads", 1)? as u32,
        ),
        _ => bail!(
            "docker-api | front | submit | memory | invert | scan | relay | mmap-write | verify | names | write | verify-big | write-order | read | listing | small"
        ),
    }
}
