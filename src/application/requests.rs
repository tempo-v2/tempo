//! Inputs shared by extraction and the application operations that validate them.
use crate::{catalog, chess, db, uploads};
use anyhow::{Result, ensure};
use axum::Json;
use serde::Deserialize;

#[derive(Default, Deserialize)]
pub(crate) struct Page {
    #[serde(default)]
    pub(super) after: String,
    pub(super) selected: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct SaveOpening {
    pub(crate) dataset: Option<String>,
    pub(super) request: Option<String>,
    #[serde(flatten)]
    opening: catalog::OpeningInput,
    #[serde(default)]
    variations: Vec<chess::Route>,
    pub(crate) source_opening: Option<String>,
    pub(crate) destination: Option<catalog::OpeningDestination>,
}

impl SaveOpening {
    pub(crate) fn identity(
        &self,
    ) -> Result<Option<db::interactive::opening_authoring::SaveIdentity>> {
        ensure!(
            self.variations.is_empty()
                || (self.request.is_some()
                    && self
                        .dataset
                        .as_ref()
                        .is_some_and(|dataset| !dataset.is_empty())),
            db::interactive::opening_authoring::InvalidSave(
                "A multi-branch save requires its exact request and dataset identity.".into()
            )
        );
        self.request
            .as_deref()
            .map(|request| {
                db::interactive::opening_authoring::SaveIdentity::new(
                    self.dataset.as_deref().unwrap_or(""),
                    request,
                    &self.opening,
                    self.destination.as_ref(),
                    self.source_opening.as_deref(),
                )?
                .with_variations(&self.variations)
            })
            .transpose()
    }
    pub(crate) fn prepare(
        &self,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(catalog::OpeningPlan, Vec<catalog::OpeningPlan>, Vec<String>)> {
        let (plan, mut positions) = catalog::prepare_opening_save_until(&self.opening, stopped)?;
        let mut variations = Vec::new();
        for route in &self.variations {
            ensure!(!stopped(), "Opening preparation expired.");
            ensure!(
                (self.opening.start_at == 0 && self.source_opening.is_none())
                    || (route.fen == self.opening.route.fen
                        && route.moves.get(..self.opening.start_at)
                            == self.opening.route.moves.get(..self.opening.start_at)),
                "Every branch must share the selected opening lead-in."
            );
            let branch = catalog::OpeningInput {
                name: self.opening.name.clone(),
                color: self.opening.color.clone(),
                route: route.clone(),
                start_at: self.opening.start_at,
            };
            let (prepared, trace) = catalog::prepare_opening_save_until(&branch, stopped)?;
            positions.extend(trace);
            variations.push(prepared);
        }
        Ok((plan, variations, positions))
    }
}

#[derive(Deserialize)]
pub(crate) struct PackCursor {
    #[serde(default)]
    pub(super) after: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GamesUpload {
    pub(crate) dataset: Option<String>,
    pub(super) request: Option<String>,
    pub(super) username: String,
    pub(super) pgn: String,
}

impl GamesUpload {
    pub(super) fn decode(bytes: &[u8], stopped: &dyn Fn() -> bool) -> Result<Self> {
        ensure!(!stopped(), uploads::Unavailable);
        // serde's slice decoder is a synchronous, size-bounded step. The
        // upload's physical preparation permit remains owned until it exits.
        let decoded = Json::<Self>::from_bytes(bytes);
        ensure!(!stopped(), uploads::Unavailable);
        Ok(decoded?.0)
    }
}
