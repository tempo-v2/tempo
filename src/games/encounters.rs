//! Read archived mainlines over a caller-specified half-open interval of local dates.
//! Keep the cursor within one read snapshot. Empty pages may occur at UTC boundaries.
use super::{
    CoverageWindow, Mainline, color, coverage_archive_page, pattern_day, pattern_high_water,
};
use anyhow::{Context, Result, ensure};
use chrono::{Days, NaiveDate};
use pgn_reader::shakmaty::Color;
use rusqlite::Connection;

const MAX_GAMES: usize = 32_768;
const MAX_BYTES: usize = 32 * 1024 * 1024;

pub(crate) struct DatedMainlines {
    window: CoverageWindow,
    first: NaiveDate,
    end: NaiveDate,
    games: usize,
    bytes: usize,
}
type DatedGame = (NaiveDate, Color, Mainline);

impl DatedMainlines {
    pub(crate) fn new(db: &Connection, first: NaiveDate, end: NaiveDate) -> Result<Self> {
        ensure!(first < end, "empty mainline date interval");
        // UTC source dates may be one day either side of the local date.
        let window = CoverageWindow {
            after: first
                .checked_sub_days(Days::new(1))
                .context("invalid source date")?
                .to_string(),
            ceiling: end.to_string(),
            ordinal: 0,
            latest: pattern_high_water(db)?,
        };
        Ok(Self {
            window,
            first,
            end,
            games: 0,
            bytes: 0,
        })
    }

    pub(crate) fn next_page(
        &mut self,
        db: &Connection,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Vec<DatedGame>>> {
        ensure!(!stopped(), "mainline capture stopped");
        let page = coverage_archive_page(db, &self.window)?;
        if page.is_empty() {
            return Ok(None);
        }
        let mut mainline = db.prepare_cached(
            "SELECT CASE WHEN length(game_ir)<=?2 THEN game_ir END FROM games WHERE ordinal=?1",
        )?;
        let mut output = Vec::with_capacity(page.len());
        for game in page {
            self.games += 1;
            ensure!(self.games <= MAX_GAMES, "mainline game budget exceeded");
            ensure!(!stopped(), "mainline capture stopped");
            self.window.advance(&game);
            self.bytes +=
                game.id.len() + game.color.len() + game.source_day.len() + size_of::<i64>();
            ensure!(self.bytes <= MAX_BYTES, "mainline capture too large");
            let Some(date) = pattern_day(db, &game.id)? else {
                continue;
            };
            let date = date.parse::<NaiveDate>()?;
            if !(self.first..self.end).contains(&date) {
                continue;
            }
            let learner = color(&game.color)?;
            let ir: Vec<u8> = mainline
                .query_row((game.ordinal, Mainline::MAX_ENCODED_BYTES), |row| {
                    row.get(0)
                })?;
            self.bytes += ir.len();
            ensure!(self.bytes <= MAX_BYTES, "mainline capture too large");
            output.push((date, learner, Mainline::decode(&ir)?));
        }
        Ok(Some(output))
    }
}
