# bmux_cli_schema

CLI argument definitions for bmux.

## Overview

Declares the structs and enums that define bmux's command-line interface with
`bmux_cli_args`. Its only dependency is that crate, so the docs site can import
it to generate the CLI reference page without pulling in the bmux runtime.

## Features

- Complete CLI tree definition (all subcommands, flags, arguments)
- Value enums for structured CLI inputs (log levels, recording formats, etc.)
- Shared between the binary crate and the docs site

## Core Types

- **`Cli`**: Root command line (`bmux_cli_args::Parser`)
- **`Command`**: Top-level subcommand enum (`attach`, `server`, `config`, `sandbox`, etc.)
- Value enums: `LogLevel`, `SlotOutputFormat`, `SandboxSourceArg`, etc.

## Usage

```rust
use bmux_cli_args::Parser;
use bmux_cli_schema::Cli;

let cli = Cli::parse();
```
