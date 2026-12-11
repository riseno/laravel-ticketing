use laravel::model::{Changes, Hooks, model};
use laravel::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{Money, Percent};

/// What an [`OrderLine`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LineKind {
    /// Tickets of a ticket type, or for a line of a bundle's, the bundle's tickets of one of its
    /// ticket types, at their share of its price.
    Ticket,
    /// One seat, at its price.
    Seat,
    /// Bundles, at the bundle's price, with a ticket line under it for each ticket type in it.
    Bundle,
    /// A promo code's discount on the line it's under, as a negative amount.
    Discount,
    /// A tax on the line it's under, included in its price or added to it.
    Tax,
    /// A booking fee on the order, with its taxes under it.
    Fee,
}

/// A line of an order, kept as it was priced at checkout, with the rates and fees in force then,
/// so nothing changed later alters it: its tickets, seats or bundles, the discount, the taxes and
/// the fees. The order's `subtotal`, `discount`, `tax`, `fees` and `total` add them up, and an
/// invoice can be rendered from them.
///
/// Lines are numbered from 1, and a discount, a tax, or a bundle's ticket line names the line it's
/// under in `parent`. A fee's taxes are under the fee. Refunds are shared out from them, so
/// updating or deleting one fails.
///
/// ```no_run
/// use laravel_ticketing::{LineKind, Order};
///
/// # async fn example(order: Order) -> laravel::Result<()> {
/// for line in order.lines().get().await? {
///     match line.kind {
///         LineKind::Tax if line.inclusive => println!("  incl. {} {}%: {}", line.description, line.percent, line.amount),
///         LineKind::Tax => println!("  {} {}%: {}", line.description, line.percent, line.amount),
///         _ => println!("{} × {} at {}: {}", line.quantity, line.description, line.unit_price, line.amount),
///     }
/// }
/// # Ok(()) }
/// ```
#[model(table = "ticketing_order_lines", hooks)]
#[non_exhaustive]
pub struct OrderLine {
    pub id: i64,
    pub order_id: i64,
    /// Its place in the order, from 1.
    pub number: i64,
    pub kind: LineKind,
    /// The number of the line it's under: for a discount or a tax, the line it's on; for a
    /// bundle's ticket line, the bundle's. `None` for a line of the order itself.
    pub parent: Option<i64>,
    /// What's sold or charged: a ticket type's name, a seat's, a bundle's, a promo code, a tax's
    /// or a fee's name.
    pub description: String,
    pub ticket_type_id: Option<i64>,
    pub seat_id: Option<i64>,
    pub bundle_id: Option<i64>,
    /// The tax rate a tax line was worked out with.
    pub tax_rate_id: Option<i64>,
    /// The fee a fee line was worked out with.
    pub fee_id: Option<i64>,
    pub quantity: i64,
    /// What one costs: `amount` is `quantity` times it.
    #[embed]
    pub unit_price: Money,
    /// What the line comes to, negative for a discount, in the columns `amount` and `currency`.
    #[embed(prefix = "")]
    pub amount: Money,
    /// What `percent` is of: for a tax, the price it's on after its discount, less the taxes the
    /// price includes; for a percentage fee, what the tickets cost after their discount. Nothing
    /// for other lines.
    #[embed]
    pub base: Money,
    /// A tax's or a percentage fee's rate, in percent, and none for other lines.
    #[default]
    pub percent: Percent,
    /// For a tax, whether the price includes it, so the total doesn't add it.
    #[default]
    pub inclusive: bool,
    /// For a fee, whether the organiser pays it, so the total doesn't add it.
    #[default]
    pub absorbed: bool,
    /// For a fee, whether a refund of tickets gives back their share of it.
    #[default]
    pub refundable: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Hooks for OrderLine {
    async fn updating(&mut self, _changes: &Changes<Self>) -> laravel::Result<()> {
        Err(kept())
    }

    async fn deleting(&self) -> laravel::Result<()> {
        Err(kept())
    }
}

fn kept() -> laravel::Error {
    laravel::Error::msg(
        "an order's lines are kept as it was priced, and its refunds are shared out from them",
    )
}

impl OrderLine {
    /// Whether the order's total adds the line: tickets, seats and bundles of the order itself,
    /// discounts, fees the buyer pays, and taxes that aren't in the prices.
    ///
    /// ```no_run
    /// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
    /// let lines = order.lines().get().await?;
    /// let total: i64 = lines.iter().filter(|line| line.counts()).map(|line| line.amount.amount).sum();
    /// assert_eq!(total, order.total.amount);
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn counts(&self) -> bool {
        match self.kind {
            LineKind::Ticket | LineKind::Seat | LineKind::Bundle => self.parent.is_none(),
            LineKind::Discount => true,
            LineKind::Tax => !self.inclusive,
            LineKind::Fee => !self.absorbed,
        }
    }
}
