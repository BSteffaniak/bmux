//! Lists the machine's GPU adapters for `bmux render backends`, one JSON line at a time.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bmux_gpu::{ContextOptions, GpuContext, check_device, enumerate};
use bmux_render_policy::{AdapterRequest, AdapterSelector, ProbeLine, Vendor};
use std::io::Write as _;
use std::process::ExitCode;

fn print(line: &ProbeLine) -> std::io::Result<()> {
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(&mut output, line)?;
    // Flushed line by line: a driver may crash on the next adapter.
    writeln!(output)?;
    output.flush()
}

fn check(index: usize) -> Result<(), String> {
    let request = AdapterRequest {
        adapter: Some(AdapterSelector::Index(index)),
        ..AdapterRequest::default()
    };
    let created = GpuContext::create(&request, &ContextOptions::default(), None)
        .map_err(|error| error.to_string())?;
    check_device(&created.context)
}

fn main() -> ExitCode {
    let mut checked = false;
    let mut without = Vec::new();
    for argument in std::env::args().skip(1) {
        if argument == "--check" {
            checked = true;
        } else if let Some(vendor) = argument
            .strip_prefix("--without=")
            .and_then(Vendor::from_name)
        {
            without.push(vendor);
        } else {
            eprintln!("usage: bmux-gpu-probe [--check] [--without=nvidia|amd|intel]...");
            return ExitCode::from(2);
        }
    }
    // SAFETY: this program has started no thread yet.
    unsafe { bmux_gpu::drivers::leave_out(&without) };
    let adapters = enumerate();
    let indexes: Vec<usize> = adapters.iter().map(|adapter| adapter.index).collect();
    let mut printed = print(&ProbeLine::Adapters(adapters));
    if checked {
        for index in indexes {
            printed = printed.and_then(|()| {
                print(&ProbeLine::Checking(index))?;
                print(&ProbeLine::Checked {
                    index,
                    failure: check(index).err(),
                })
            });
        }
    }
    if let Err(error) = printed {
        eprintln!("bmux-gpu-probe: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
