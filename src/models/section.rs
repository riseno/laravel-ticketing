use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, col, values};
use laravel::model::{HasMany, model};
use laravel::time::Timestamp;

use crate::{Error, Seat};

const SECTIONS: &str = "ticketing_sections";
const SEATS: &str = "ticketing_seats";

/// A part of a [`Venue`](crate::Venue), such as the stalls or the balcony, with rows of [`Seat`]s.
///
/// ```no_run
/// # async fn example(hall: laravel_ticketing::Venue) -> laravel::Result<()> {
/// let stalls = hall.sections().create().name("Stalls").await?;
/// stalls.add_row("A", 1..=20).accessible([1, 2]).companion([3]).await?;
/// stalls.add_row("B", 1..=20).await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_sections")]
#[non_exhaustive]
pub struct Section {
    pub id: i64,
    pub venue_id: i64,
    pub name: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[has_many]
    pub seats: HasMany<Seat>,
}

impl Section {
    /// Start adding a row behind the rows already there, with a seat for each number, from left
    /// to right. Awaiting it returns the row's seats.
    ///
    /// ```no_run
    /// # async fn example(stalls: laravel_ticketing::Section) -> laravel::Result<()> {
    /// let row = stalls.add_row("A", 1..=20).accessible([1, 2]).companion([3]).await?;
    /// let boxes = stalls.add_row("Box", ["L1", "L2", "R1", "R2"]).await?;
    /// # Ok(()) }
    /// ```
    pub fn add_row<N: ToString>(
        &self,
        name: impl Into<String>,
        numbers: impl IntoIterator<Item = N>,
    ) -> AddRow<'_> {
        AddRow {
            section: self,
            row: name.into(),
            numbers: numbers
                .into_iter()
                .map(|number| number.to_string())
                .collect(),
            accessible: Vec::new(),
            companion: Vec::new(),
        }
    }
}

/// A row being added: [`Section::add_row`] starts it, and awaiting it adds the seats.
///
/// ```no_run
/// # async fn example(stalls: laravel_ticketing::Section) -> laravel::Result<()> {
/// let seats = stalls.add_row("A", 1..=20).accessible([1, 2]).companion([3]).await?;
/// # Ok(()) }
/// ```
#[must_use = "a row is added only when it's awaited"]
pub struct AddRow<'a> {
    section: &'a Section,
    row: String,
    numbers: Vec<String>,
    accessible: Vec<String>,
    companion: Vec<String>,
}

impl AddRow<'_> {
    /// Mark these seats as accessible, such as wheelchair spaces. Best-available picking leaves
    /// them for holds that ask for one.
    ///
    /// ```no_run
    /// # async fn example(stalls: laravel_ticketing::Section) -> laravel::Result<()> {
    /// stalls.add_row("A", 1..=20).accessible([1, 20]).await?;
    /// # Ok(()) }
    /// ```
    pub fn accessible<N: ToString>(mut self, numbers: impl IntoIterator<Item = N>) -> Self {
        self.accessible = numbers.into_iter().map(|n| n.to_string()).collect();
        self
    }

    /// Mark these seats as companion seats, sold only with an accessible seat.
    ///
    /// ```no_run
    /// # async fn example(stalls: laravel_ticketing::Section) -> laravel::Result<()> {
    /// stalls.add_row("A", 1..=20).accessible([1]).companion([2]).await?;
    /// # Ok(()) }
    /// ```
    pub fn companion<N: ToString>(mut self, numbers: impl IntoIterator<Item = N>) -> Self {
        self.companion = numbers.into_iter().map(|n| n.to_string()).collect();
        self
    }

    async fn run(self) -> laravel::Result<Vec<Seat>> {
        let section = self.section;
        let invalid = |message: String| Error::InvalidSeats { message };
        if self.numbers.is_empty() {
            return Err(invalid(format!("row {} needs at least one seat", self.row)).into());
        }
        if let Some(number) = self
            .accessible
            .iter()
            .chain(&self.companion)
            .find(|number| !self.numbers.contains(number))
        {
            return Err(invalid(format!("row {} has no seat {number}", self.row)).into());
        }
        db::transaction_with_attempts(5, async |_| {
            // The section's row first, so rows added at once take turns for their places...
            db::table(SECTIONS)
                .filter(col("id").eq(section.id))
                .update(values! { name: col("name") })
                .await?;
            let in_section = db::table(SEATS).filter(col("section_id").eq(section.id));
            if in_section
                .clone()
                .filter(col("row").eq(&self.row))
                .exists()
                .await?
            {
                return Err(invalid(format!(
                    "{} has a row {} already; give the new row another name",
                    section.name, self.row
                ))
                .into());
            }
            let row_index = in_section
                .max::<i64>("row_index")
                .await?
                .map_or(0, |last| last + 1);
            let before = Section::query()
                .filter(Section::venue_id.eq(section.venue_id) & Section::id.lt(section.id))
                .count()
                .await?;
            let seats = i64::try_from(self.numbers.len()).unwrap_or(i64::MAX);
            let section_rank = i64::try_from(before).unwrap_or(0) * 100_000_000;
            let now = laravel::now().timestamp();
            let numbered: Vec<(i64, &String)> = (0..).zip(&self.numbers).collect();
            for chunk in numbered.chunks(500) {
                let rows: Vec<_> = chunk
                    .iter()
                    .map(|&(position, number)| {
                        // Half-seats from the middle of the row, so its two middle seats rank
                        // alike...
                        let off_middle = (2 * position - (seats - 1)).abs();
                        values! {
                            venue_id: section.venue_id,
                            section_id: section.id,
                            row: &self.row,
                            number: number,
                            label: format!("{}, row {}, seat {number}", section.name, self.row),
                            row_index: row_index,
                            position: position,
                            rank: section_rank + row_index * 10_000 + off_middle,
                            accessible: self.accessible.contains(number),
                            companion: self.companion.contains(number),
                            x: position as f64 - (seats - 1) as f64 / 2.0,
                            y: row_index as f64,
                            created_at: now,
                            updated_at: now,
                        }
                    })
                    .collect();
                db::table(SEATS).insert(rows).await?;
            }
            Seat::query()
                .filter(Seat::section_id.eq(section.id) & Seat::row.eq(&self.row))
                .order_by(Seat::position)
                .get()
                .await
        })
        .await
    }
}

impl<'a> IntoFuture for AddRow<'a> {
    type Output = laravel::Result<Vec<Seat>>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}
