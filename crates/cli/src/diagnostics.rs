use std::path::Path;

use serde_json::{Value, json};
use sift_core::AppConfig;
use sift_core::diagnostics::{Diagnostics, ErrorCategory};
use time::OffsetDateTime;

use crate::output::{ErrorKind, Failure};
use crate::settings::write_new_file;

pub fn report(file: Option<&Path>) -> Result<Vec<Value>, Failure> {
    let mut diagnostics = Diagnostics::default();
    // A standalone invocation has not tried any connections. Check the
    // config read only, without resolving profiles or opening credentials.
    if AppConfig::load().is_err() {
        diagnostics.record(OffsetDateTime::now_utc(), ErrorCategory::Configuration);
    }
    let report = diagnostics.report();
    if let Some(file) = file {
        // Protect the configuration filename even when config has not yet
        // been created. The file path is never included in the report.
        if file
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("config.toml"))
        {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "Choose a diagnostics file other than config.toml.",
            ));
        }
        write_new_file(file, report.as_bytes())?;
    }
    Ok(vec![json!({
        "effect": if file.is_some() { "confirmed" } else { "none" },
        "report": report,
    })])
}
