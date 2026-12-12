//! Saved message-table layouts. Preview and persistence use the same desktop edit.

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use sift_core::config::{
    AppConfig, ConfigError, MessageColumn, MessageSort, MessageTableSettings, NamespaceProfile,
    SortDirection, TriageView, TriageViewEdit, TriageViewSettings,
};
use uuid::Uuid;

use crate::args::MAX_PEEK;
use crate::output::{ErrorKind, Failure};
use crate::profile;

#[derive(Debug, Args)]
pub struct Edit {
    #[arg(long)]
    profile: String,
    /// Persist this local change instead of previewing it.
    #[arg(long)]
    apply: bool,
}

#[derive(Debug, Subcommand)]
pub enum View {
    /// List saved layouts without changing them.
    List {
        #[arg(long)]
        profile: String,
    },
    /// Show the resolved settings for a saved layout. This does not write.
    Apply {
        #[arg(long)]
        profile: String,
        #[arg(long)]
        view: String,
    },
    /// Preview adding a named layout.
    Save {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        name: String,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PEEK)))]
        limit: u32,
        #[command(flatten)]
        options: TableOptions,
    },
    /// Preview changes to a saved layout, keeping unspecified settings.
    Update {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        view: String,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PEEK)))]
        limit: Option<u32>,
        #[command(flatten)]
        options: TableOptions,
    },
    /// Preview renaming a saved layout.
    Rename {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        view: String,
        #[arg(long)]
        name: String,
    },
    /// Preview removing a saved layout.
    Remove {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        view: String,
    },
}

impl View {
    pub const fn command_name(&self) -> &'static str {
        match self {
            Self::List { .. } => "view.list",
            Self::Apply { .. } => "view.apply",
            Self::Save { .. } => "view.save",
            Self::Update { .. } => "view.update",
            Self::Rename { .. } => "view.rename",
            Self::Remove { .. } => "view.remove",
        }
    }

    pub fn run(self) -> Result<Vec<Value>, Failure> {
        let edit = match &self {
            Self::List { profile } => {
                let config = profile::load()?;
                return Ok(profile::select(&config, profile)?
                    .triage_views()
                    .iter()
                    .map(|view| json!(view))
                    .collect());
            }
            Self::Apply { profile, view } => {
                let config = profile::load()?;
                return Ok(vec![json!(find_view(
                    profile::select(&config, profile)?,
                    view
                )?)]);
            }
            Self::Save { edit, .. }
            | Self::Update { edit, .. }
            | Self::Rename { edit, .. }
            | Self::Remove { edit, .. } => edit,
        };
        let change = |config: &mut AppConfig| -> Result<_, ViewFailure> {
            let id = profile::select(config, &edit.profile)?.id;
            let profile = config
                .profile_mut(id)
                .ok_or_else(Failure::invalid_profile)?;
            let (before, change) = self.plan(profile)?;
            let saved = profile.edit_triage_view(change).map_err(|_| {
                Failure::new(
                    ErrorKind::InvalidInput,
                    "The view name conflicts or is empty.",
                )
            })?;
            let after = saved.and_then(|id| profile.triage_views().iter().find(|v| v.id == id));
            let mut after = json!(after);
            if !edit.apply && before.is_none() {
                // A preview cannot reserve the ID that a later save will generate.
                after["id"] = Value::Null;
            }
            Ok(vec![json!({
                "profile_id": id, "before": before, "after": after,
                "effect": if edit.apply { "confirmed" } else { "preview" },
            })])
        };
        if edit.apply {
            AppConfig::update(change).map(|(_, result)| result)
        } else {
            change(&mut profile::load()?)
        }
        .map_err(|failure| failure.0)
    }

    fn plan(
        &self,
        profile: &NamespaceProfile,
    ) -> Result<(Option<TriageView>, TriageViewEdit), Failure> {
        let original = match self {
            Self::Save {
                name,
                limit,
                options,
                ..
            } => {
                let mut table = MessageTableSettings::default();
                options.apply(&mut table)?;
                return Ok((
                    None,
                    TriageViewEdit::Save {
                        name: name.clone(),
                        settings: TriageViewSettings {
                            table,
                            peek_count: *limit,
                        },
                    },
                ));
            }
            Self::Update { view, .. } | Self::Rename { view, .. } | Self::Remove { view, .. } => {
                find_view(profile, view)?
            }
            Self::List { .. } | Self::Apply { .. } => unreachable!("read-only view"),
        };
        let id = original.id;
        let change = match self {
            Self::Update { limit, options, .. } => {
                let mut settings = original.settings.clone();
                if let Some(limit) = limit {
                    settings.peek_count = *limit;
                }
                if !(1..=MAX_PEEK).contains(&settings.peek_count) {
                    return Err(Failure::new(
                        ErrorKind::InvalidInput,
                        "Specify a limit of 1–250.",
                    ));
                }
                options.apply(&mut settings.table)?;
                TriageViewEdit::Update { id, settings }
            }
            Self::Rename { name, .. } => TriageViewEdit::Rename {
                id,
                name: name.clone(),
            },
            Self::Remove { .. } => TriageViewEdit::Delete(id),
            _ => unreachable!("only existing views reach this point"),
        };
        Ok((Some(original.clone()), change))
    }
}

pub(crate) fn find_view<'a>(
    profile: &'a NamespaceProfile,
    selector: &str,
) -> Result<&'a TriageView, Failure> {
    let id = Uuid::parse_str(selector).ok();
    let name = selector.trim().to_lowercase();
    let mut matches = profile
        .triage_views()
        .iter()
        .filter(|view| id == Some(view.id) || view.name.to_lowercase() == name);
    let view = matches.next().ok_or_else(|| {
        Failure::new(
            ErrorKind::NotFound,
            "No matching saved view exists on this profile.",
        )
    })?;
    if matches.next().is_some() {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "The saved view selector is ambiguous.",
        ));
    }
    Ok(view)
}

struct ViewFailure(Failure);

impl From<ConfigError> for ViewFailure {
    fn from(_: ConfigError) -> Self {
        Self(Failure::new(
            ErrorKind::Failed,
            "Could not update the Sift configuration.",
        ))
    }
}

impl From<Failure> for ViewFailure {
    fn from(error: Failure) -> Self {
        Self(error)
    }
}

#[derive(Debug, Args, Default)]
pub struct TableOptions {
    #[arg(long)]
    filter: Option<String>,
    #[arg(long, value_parser = parse_column)]
    search_column: Option<MessageColumn>,
    /// Search all columns, including hidden ones, without changing visibility.
    #[arg(long, conflicts_with = "search_column")]
    search_all_columns: bool,
    #[arg(long, conflicts_with = "no_search_body")]
    search_body: bool,
    #[arg(long)]
    no_search_body: bool,
    #[arg(long, value_parser = parse_column)]
    sort: Option<MessageColumn>,
    /// Restore the original loaded row order.
    #[arg(long, conflicts_with_all = ["sort", "ascending", "descending"])]
    clear_sort: bool,
    #[arg(long, conflicts_with = "descending")]
    ascending: bool,
    #[arg(long)]
    descending: bool,
    /// Comma-separated visible table columns.
    #[arg(long, value_delimiter = ',', value_parser = parse_column)]
    columns: Vec<MessageColumn>,
    /// Restore the desktop's default column visibility.
    #[arg(long, conflicts_with_all = ["columns", "show_all_columns"])]
    default_columns: bool,
    /// Make every column visible, including opt-in columns.
    #[arg(long, conflicts_with = "columns")]
    show_all_columns: bool,
}

impl TableOptions {
    pub fn is_active(&self) -> bool {
        self.filter.is_some()
            || self.search_column.is_some()
            || self.clear_sort
            || self.search_all_columns
            || self.default_columns
            || self.show_all_columns
            || self.search_body
            || self.no_search_body
            || self.sort.is_some()
            || self.ascending
            || self.descending
            || !self.columns.is_empty()
    }

    pub(crate) fn apply(&self, table: &mut MessageTableSettings) -> Result<(), Failure> {
        if let Some(query) = &self.filter {
            table.query.clone_from(query);
        }
        if self.search_all_columns {
            table.scope = None;
        } else if let Some(column) = self.search_column {
            table.scope = Some(column);
        }
        if self.search_body || self.no_search_body {
            table.search_body = self.search_body;
        }
        if self.clear_sort {
            table.sort = None;
        } else if let Some(column) = self.sort
            && table.sort.as_ref().is_none_or(|sort| sort.column != column)
        {
            table.sort = Some(MessageSort {
                column,
                direction: column.default_sort_direction(),
            });
        }
        if self.ascending || self.descending {
            let sort = table.sort.as_mut().ok_or_else(|| {
                Failure::new(
                    ErrorKind::InvalidInput,
                    "Specify a sort column before changing its direction.",
                )
            })?;
            sort.direction = if self.descending {
                SortDirection::Descending
            } else {
                SortDirection::Ascending
            };
        }
        if self.default_columns {
            table.reset_columns();
        } else if self.show_all_columns {
            table.show_all_columns(&MessageColumn::ALL);
        } else if !self.columns.is_empty() {
            for column in MessageColumn::ALL {
                table.set_column_visible(column, self.columns.contains(&column));
            }
        }
        Ok(())
    }
}

fn parse_column(input: &str) -> Result<MessageColumn, &'static str> {
    serde_json::from_value(json!(input.replace('-', "_")))
        .map_err(|_| "Unrecognized message table column.")
}
