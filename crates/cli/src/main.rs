mod archive;
mod args;
mod bulk;
mod dashboard;
mod demo;
mod diagnostics;
mod driver;
mod investigation;
mod lock_session;
mod management;
mod output;
mod payload;
mod profile;
mod profile_edit;
mod records;
mod replay_receipt_route;
mod rule;
mod saved;
mod search;
mod settings;
mod stateless;
mod template;
mod triage;
mod vault;
mod views;
mod writes;

use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Duration;

use args::{Action, Cli, Output};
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

    run(cli)
}

struct StreamFailure {
    error: Failure,
    blocked: bool,
}

impl StreamFailure {
    // Finish requested manifests and reports before ending a blocked pipe.
    fn finish(self) -> Failure {
        if self.blocked {
            std::process::exit(i32::from(self.error.kind.exit()));
        }
        self.error
    }
}

// A stopped pipe reader must not prevent the deadline owner from handling Ctrl+C.
fn write_sample(
    command: &'static str,
    item: serde_json::Value,
    deadline: &driver::Deadline,
    count: &mut usize,
) -> Result<(), StreamFailure> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let failed = |_| StreamFailure {
        error: Failure::new(ErrorKind::Failed, "Could not write the complete output."),
        blocked: false,
    };
    std::thread::Builder::new()
        .spawn(move || {
            let mut out = io::stdout().lock();
            let result = output::write_item(&mut out, command, &item).and_then(|()| out.flush());
            let _ = tx.send(result);
        })
        .map_err(failed)?;
    match deadline.wait(&rx) {
        Ok(result) => result.map_err(failed)?,
        Err(error) => {
            // A signal can race the acknowledgement of a flushed item. If the
            // pipe is still blocked, no terminal record can safely follow it.
            let blocked = !matches!(rx.recv_timeout(Duration::from_millis(100)), Ok(Ok(())));
            if !blocked {
                *count += 1;
            }
            return Err(StreamFailure { error, blocked });
        }
    }
    *count += 1;
    Ok(())
}

fn output_format(command: &str, requested: Output) -> Output {
    match command {
        "session.stdio" | "demo.stdio" => Output::Jsonl,
        _ => requested,
    }
}

fn dashboard_stream(watch: bool, format: Output) -> Result<Option<usize>, Failure> {
    if watch && !matches!(format, Output::Jsonl) {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Dashboard watch requires --output jsonl.",
        ));
    }
    Ok(watch.then_some(0))
}

fn run(cli: Cli) -> ExitCode {
    let command = cli.command_name();
    let format = output_format(command, cli.output);
    let timeout = Duration::from_millis(cli.timeout_ms);
    let mut stream_count = None;
    let result = match cli.action() {
        Ok(Action::ReceiveAndSettle {
            binding,
            limit,
            action,
            approval,
            include_payload,
        }) => lock_session::receive_and_settle(
            binding,
            limit,
            &action,
            &approval,
            include_payload,
            timeout,
        ),
        Ok(Action::Stdio {
            binding,
            lifetime_ms,
        }) => match lock_session::run_stdio(binding, Duration::from_millis(lifetime_ms), timeout) {
            Ok(code) => return ExitCode::from(code),
            Err(error) => return finish(command, Output::Jsonl, &error.into(), None),
        },

        Ok(Action::Archive(request)) => {
            archive::run(&request, timeout, format, &mut stream_count).unwrap_or_else(Into::into)
        }
        Ok(Action::Investigate(options)) => options.run(timeout, format, &mut stream_count),
        Ok(Action::Reopen(open)) => open
            .run(timeout, format, &mut stream_count)
            .unwrap_or_else(Into::into),
        Ok(Action::Search(options, trace)) => {
            options.run(trace, timeout, format, &mut stream_count)
        }
        Ok(Action::Triage(request)) => triage::run(request, timeout).into(),
        Ok(Action::View(view)) => view.run().into(),
        Ok(Action::Summary {
            profile,
            target,
            options,
        }) => (|| {
            let mut items = Vec::new();
            stream_count = dashboard_stream(options.watch.is_some(), format)?;
            dashboard::run(
                &profile,
                target.as_ref(),
                &options,
                timeout,
                |item, deadline| {
                    if let Some(count) = &mut stream_count {
                        write_sample(command, item, deadline, count)
                            .map_err(StreamFailure::finish)?;
                    } else {
                        items.push(item);
                    }
                    Ok(())
                },
            )?;
            Ok(items)
        })()
        .into(),
        Ok(Action::Capabilities) => Ok(vec![output::capabilities()]).into(),
        Ok(Action::Demo { events, read }) => demo::run(events, read).into(),
        Ok(Action::Settings(command)) => settings::run(command).into(),
        Ok(Action::Diagnostics(file)) => diagnostics::report(file.as_deref()).into(),
        Ok(Action::Payload(command)) => payload::run(command).into(),
        Ok(Action::Rule(command)) => command.run(timeout).into(),
        Ok(Action::Profile(command)) => profile_edit::run(command, timeout).into(),
        Ok(Action::Manage { profile, request }) => {
            management::run(&profile, request, timeout).into()
        }
        Ok(Action::ValidateTemplate(args)) => template::validate(&args),
        Ok(Action::Preset(args)) => template::preset(&args).into(),
        Ok(Action::Remote { profile, read }) => driver::remote(&profile, read, timeout).into(),
        Ok(Action::Send(args)) => writes::publish(&args, false, timeout),
        Ok(Action::Batch(args)) => writes::publish(&args, true, timeout),
        Ok(Action::Bulk(args)) => bulk::run(&args, timeout),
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
    finish(command, format, &result, stream_count)
}

fn finish(
    command: &'static str,
    format: Output,
    result: &Outcome,
    stream_count: Option<usize>,
) -> ExitCode {
    let effects_possible = result.could_have_written();
    driver::set_receipt_at_risk(effects_possible);
    let code = result.error.as_ref().map_or(0, |error| error.kind.exit());
    if let Some(error) = &result.error {
        let _ = writeln!(io::stderr(), "sift-cli: {}", error.message);
    }
    let written = if let Some(count) = stream_count {
        let error = result.error.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send(output::write_stream_status(
                &mut io::stdout().lock(),
                command,
                count,
                error.as_ref(),
            ));
        });
        let Ok(written) = rx.recv_timeout(Duration::from_secs(1)) else {
            return ExitCode::from(if code == 0 {
                ErrorKind::Failed.exit()
            } else {
                code
            });
        };
        written
    } else {
        output::write_result(&mut io::stdout().lock(), format, command, result)
    };
    if written.is_err() {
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
