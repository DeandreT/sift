mod args;
mod driver;
mod output;
mod profile;
mod records;

use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Duration;

use args::{Action, Cli};
use clap::{Parser, error::ErrorKind as ParseError};
use output::{ErrorKind, Failure};

fn main() -> ExitCode {
    // Library panic messages can contain input or broker data.
    std::panic::set_hook(Box::new(|_| {
        let _ = writeln!(io::stderr(), "sift-cli: internal error.");
    }));
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ParseError::DisplayHelp | ParseError::DisplayVersion
            ) =>
        {
            return match error.print() {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::from(ErrorKind::Failed.exit()),
            };
        }
        Err(_) => {
            // clap's detailed diagnostics can echo argv. Never print user
            // input supplied to an invalid option.
            let _ = writeln!(io::stderr(), "sift-cli: invalid arguments; use --help.");
            return ExitCode::from(ErrorKind::InvalidInput.exit());
        }
    };

    let command = cli.command_name();
    let format = cli.output;
    let timeout = Duration::from_millis(cli.timeout_ms);
    let result = cli.action().and_then(|action| match action {
        Action::Capabilities => Ok(vec![output::capabilities()]),
        Action::Profiles => Ok(profile::list(&profile::load()?)),
        Action::Remote { profile, read } => driver::remote(&profile, read, timeout),
    });
    let code = result
        .as_ref()
        .map_or_else(|error| error.kind.exit(), |_| 0);
    if let Err(error) = &result {
        let _ = writeln!(io::stderr(), "sift-cli: {}", error.message);
    }
    if output::write_result(&mut io::stdout().lock(), format, command, result).is_err() {
        let error = Failure::new(ErrorKind::Failed, "Could not write the complete output.");
        let _ = writeln!(io::stderr(), "sift-cli: {}", error.message);
        return ExitCode::from(error.kind.exit());
    }
    ExitCode::from(code)
}
