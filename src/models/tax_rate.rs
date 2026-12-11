use laravel::model::{Changes, Draft, Hooks, model};
use laravel::numeric::Decimal;
use laravel::time::Timestamp;

use crate::Error;

/// A named tax, such as "VAT 20%", on an event's tickets or on one ticket type's. A ticket type
/// with rates of its own is taxed by those, and the others by their event's. Several rates on one
/// ticket type, such as a state's and a city's, are each a percentage of the same price.
///
/// A rate is in the prices unless it says otherwise, as in Europe: a ticket at 49.00 with VAT
/// 20% included costs 49.00, 8.17 of it VAT. Where tax is added at checkout, as for US sales
/// tax, make it `.inclusive(false)`: 49.00 then costs 49.00 plus the tax. A ticket type that's
/// zero-rated or exempt has a rate of `"0"` of its own, named as its invoices should say.
///
/// An order keeps the rates it was priced with in its [`OrderLine`](crate::OrderLine)s, so a
/// rate changed later never changes an order made before.
///
/// ```no_run
/// use laravel_ticketing::{Event, TicketType};
///
/// # async fn example(concert: Event, children: TicketType) -> laravel::Result<()> {
/// concert.tax_rates().create().name("VAT").percent("20").await?;
/// concert.tax_rates().create().name("Sales tax").percent("8.875").inclusive(false).await?;
/// children.tax_rates().create().name("VAT zero-rated").percent("0").await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_tax_rates", hooks)]
#[non_exhaustive]
pub struct TaxRate {
    pub id: i64,
    /// The event whose ticket types it taxes, those without rates of their own.
    pub event_id: Option<i64>,
    /// The ticket type it taxes, in place of its event's rates.
    pub ticket_type_id: Option<i64>,
    /// What an invoice calls it, such as `VAT`.
    pub name: String,
    /// The rate, in percent, as decimal text: `"20"`, `"8.875"`, `"0"`.
    pub percent: String,
    /// Whether the prices include it, which they do unless it says `false`, or it's added at
    /// checkout.
    #[default]
    pub inclusive: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Hooks for TaxRate {
    async fn creating(rate: &mut Draft<Self>) -> laravel::Result<()> {
        let name = rate.get(Self::name).cloned().unwrap_or_default();
        check(&name, rate.get(Self::percent).map(String::as_str))
    }

    async fn updating(&mut self, _changes: &Changes<Self>) -> laravel::Result<()> {
        check(&self.name, Some(&self.percent))
    }
}

/// Refuse a rate without a name, or whose percent isn't a number from 0 to 100.
fn check(name: &str, percent: Option<&str>) -> laravel::Result<()> {
    let invalid = |message: &str| Error::InvalidTaxRate {
        tax_rate: name.to_owned(),
        message: message.to_owned(),
    };
    if name.trim().is_empty() {
        return Err(invalid("give it the name invoices show, such as VAT").into());
    }
    if percent.and_then(self::percent).is_none() {
        return Err(invalid("its percent must be a number from 0 to 100, such as 20").into());
    }
    Ok(())
}

/// `text` as a percentage from 0 to 100, or `None`.
pub(crate) fn percent(text: &str) -> Option<Decimal> {
    let percent: Decimal = text.trim().parse().ok()?;
    (Decimal::from(0) <= percent && percent <= Decimal::from(100)).then_some(percent)
}
