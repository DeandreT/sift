mod args;
mod driver;
mod management;
mod output;
mod profile;
mod profile_edit;
mod records;
mod rule;
mod stateless;
mod template;
mod vault;
mod writes;

use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Duration;

use args::{Action, Cli};
use clap::{Parser, error::ErrorKind as ParseError};
use output::{ErrorKind, Failure, Outcome};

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
    let result = match cli.action() {
        Ok(Action::Capabilities) => Ok(vec![output::capabilities()]).into(),
        Ok(Action::Rule(command)) => command.run(timeout).into(),
        Ok(Action::Profile(command)) => profile_edit::run(command, timeout).into(),
        Ok(Action::Manage { profile, request }) => {
            management::run(&profile, request, timeout).into()
        }
        Ok(Action::ValidateTemplate(file)) => template::validate(&file).into(),
        Ok(Action::Remote { profile, read }) => driver::remote(&profile, read, timeout).into(),
        Ok(Action::Send(args)) => writes::publish(&args, false, timeout),
        Ok(Action::Batch(args)) => writes::publish(&args, true, timeout),
        Ok(Action::Replay(args)) => writes::replay(&args, timeout),
        Ok(Action::Schedule(args)) => {
            stateless::schedule(args, timeout).unwrap_or_else(|error| Err(error).into())
        }
        Ok(Action::CancelScheduled(args)) => {
            stateless::cancel(&args, timeout).unwrap_or_else(|error| Err(error).into())
        }
        Ok(Action::Receive(args)) => {
            stateless::delete(&args.source, Some(args.include_payload), timeout)
                .unwrap_or_else(|error| Err(error).into())
        }
        Ok(Action::Purge(args)) => {
            stateless::delete(&args, None, timeout).unwrap_or_else(|error| Err(error).into())
        }
        Ok(Action::Resend(args)) => {
            stateless::resend(args, timeout).unwrap_or_else(|error| Err(error).into())
        }
        Err(error) => Outcome::from(Err(error)),
    };
    let effects_possible = result.could_have_written();
    driver::set_receipt_at_risk(effects_possible);
    let code = result.error.map_or(0, |error| error.kind.exit());
    if let Some(error) = result.error {
        let _ = writeln!(io::stderr(), "sift-cli: {}", error.message);
    }
    if output::write_result(&mut io::stdout().lock(), format, command, result).is_err() {
        let error = if effects_possible {
            Failure::new(
                ErrorKind::PartialOrUnknown,
                "Could not write the complete receipt. Reconcile before retrying.",
            )
        } else {
            Failure::new(ErrorKind::Failed, "Could not write the complete output.")
        };
        let _ = writeln!(io::stderr(), "sift-cli: {}", error.message);
        return ExitCode::from(error.kind.exit());
    }
    ExitCode::from(code)
}
