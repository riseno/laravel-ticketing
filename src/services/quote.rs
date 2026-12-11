//! What an order would cost, before anything is held.

use std::future::IntoFuture;
use std::pin::Pin;

use serde::Serialize;

use crate::database::seats;
use crate::models::hold::{Spec, bundle_shares};
use crate::models::order::{self, Part};
use crate::{Bundle, Error, Money, OrderLine, PromoCode, TicketType};

/// What a checkout would charge, line by line, for a ticket type's tickets, its seats, or a
/// bundle: [`TicketType::quote`], [`TicketType::quote_seats`] and [`Bundle::quote`] start it, and
/// awaiting it prices it as checkout does, with the prices, tax rates and fees in force now.
///
/// It holds nothing and checks no stock or limits, so the hold can still refuse. A ticket type
/// with seats is priced at the seats chosen, or for `quote(n)` the best side by side a hold would
/// take now.
///
/// ```no_run
/// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
/// let quote = ga.quote(2).with_promo("EARLY").await?;
/// println!("{} with {} in fees and {} in tax", quote.total, quote.fees, quote.tax);
/// # Ok(()) }
/// ```
#[must_use = "a quote does nothing until it's awaited"]
pub struct QuoteRequest<'a> {
    sale: Sale<'a>,
    quantity: i64,
    seats: Option<Vec<i64>>,
    promo: Option<String>,
}

/// What a quote is of.
#[derive(Clone, Copy)]
enum Sale<'a> {
    TicketType(&'a TicketType),
    Bundle(&'a Bundle),
}

/// An order priced before it's made: the lines its checkout would write now, numbered as an
/// order's are, and what they add up to, as [`Order`](crate::Order)'s totals do. The lines aren't
/// saved, so their `id` and `order_id` are 0, and their times are when they were priced. It
/// serializes to JSON.
///
/// ```no_run
/// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
/// for line in ga.quote(2).await?.lines {
///     println!("{} {}", line.description, line.amount);
/// }
/// # Ok(()) }
/// ```
#[derive(Clone, Debug, Serialize)]
#[non_exhaustive]
pub struct Quote {
    pub lines: Vec<OrderLine>,
    pub subtotal: Money,
    pub discount: Money,
    pub tax: Money,
    pub fees: Money,
    pub total: Money,
}

impl<'a> QuoteRequest<'a> {
    pub(crate) const fn new(ticket_type: &'a TicketType, quantity: i64) -> Self {
        Self::of(Sale::TicketType(ticket_type), quantity, None)
    }

    pub(crate) fn of_seats(
        ticket_type: &'a TicketType,
        seats: impl IntoIterator<Item = i64>,
    ) -> Self {
        let mut seats: Vec<i64> = seats.into_iter().collect();
        seats.sort_unstable();
        seats.dedup();
        let quantity = i64::try_from(seats.len()).unwrap_or(i64::MAX);
        Self::of(Sale::TicketType(ticket_type), quantity, Some(seats))
    }

    pub(crate) const fn of_bundle(bundle: &'a Bundle, quantity: i64) -> Self {
        Self::of(Sale::Bundle(bundle), quantity, None)
    }

    const fn of(sale: Sale<'a>, quantity: i64, seats: Option<Vec<i64>>) -> Self {
        Self {
            sale,
            quantity,
            seats,
            promo: None,
        }
    }

    /// Take off what this promo code would, as checkout's [`with_promo`](crate::Checkout::with_promo)
    /// does, without taking a use of it.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let quote = ga.quote(2).with_promo("EARLY").await?;
    /// # Ok(()) }
    /// ```
    pub fn with_promo(mut self, code: impl Into<String>) -> Self {
        self.promo = Some(code.into());
        self
    }

    async fn make(self) -> laravel::Result<Quote> {
        if self.quantity < 1 {
            return Err(Error::InvalidQuantity {
                quantity: self.quantity,
            }
            .into());
        }
        let (event, parts, bundle) = match self.sale {
            Sale::TicketType(ticket_type) => {
                let part = part(ticket_type, self.quantity, self.seats).await?;
                (ticket_type.event_id, vec![part], None)
            }
            Sale::Bundle(bundle) => {
                let parts = bundled(bundle, self.quantity).await?;
                (bundle.event_id, parts, Some((bundle.id, self.quantity)))
            }
        };
        let promo = match &self.promo {
            Some(code) => Some(PromoCode::usable(event, code).await?),
            None => None,
        };
        let mut priced = order::priced(event, parts, bundle, promo.as_ref()).await?;
        // Unsaved, so priced now...
        let now = laravel::now().timestamp();
        for line in &mut priced.lines {
            (line.created_at, line.updated_at) = (now, now);
        }
        Ok(Quote {
            lines: priced.lines,
            subtotal: priced.subtotal,
            discount: priced.discount,
            tax: priced.tax,
            fees: priced.fees,
            total: priced.total,
        })
    }
}

impl<'a> IntoFuture for QuoteRequest<'a> {
    type Output = laravel::Result<Quote>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.make())
    }
}

/// `quantity` of `ticket_type` at its price now, or for one with seats, the seats chosen or the
/// best a hold would take, each at its own price or the ticket type's.
async fn part(
    ticket_type: &TicketType,
    quantity: i64,
    seats: Option<Vec<i64>>,
) -> laravel::Result<Part> {
    let price = price(ticket_type).await?;
    let seats = if ticket_type.seated {
        let spec = Spec {
            ticket_type: ticket_type.clone(),
            quantity,
            seats,
            accessible: false,
            user: None,
            seconds: 0,
            waitlist_entry: None,
            admission: None,
            bundle: None,
        };
        seats::quoted(ticket_type, &spec, price.amount).await??
    } else if let Some(seat) = seats.and_then(|seats| seats.first().copied()) {
        return Err(Error::SeatNotForSale {
            ticket_type: ticket_type.name.clone(),
            seat,
        }
        .into());
    } else {
        Vec::new()
    };
    let subtotal = if seats.is_empty() {
        price.times(quantity)?
    } else {
        Money {
            amount: seats.iter().filter_map(|seat| seat.held_price).sum(),
            ..price
        }
    };
    Ok(Part {
        ticket_type: ticket_type.clone(),
        quantity,
        subtotal,
        seats,
        bundled: false,
    })
}

/// The parts of `quantity` of `bundle`, each its share of the bundles' price, as a hold of them
/// would be.
async fn bundled(bundle: &Bundle, quantity: i64) -> laravel::Result<Vec<Part>> {
    let contents = bundle.contents().await?;
    if contents.is_empty() {
        return Err(bundle
            .invalid("it has no ticket types; put some in it first")
            .into());
    }
    let mut prices = Vec::with_capacity(contents.len());
    for (ticket_type, _) in &contents {
        prices.push(price(ticket_type).await?);
    }
    let each: Vec<i64> = contents.iter().map(|(_, each)| *each).collect();
    let shares = bundle_shares(bundle.price, quantity, &each, &prices);
    Ok((contents.into_iter().zip(shares))
        .map(|((ticket_type, each), subtotal)| Part {
            ticket_type,
            quantity: each.saturating_mul(quantity),
            subtotal,
            seats: Vec::new(),
            bundled: true,
        })
        .collect())
}

/// The ticket type's price now, or why it isn't on sale.
async fn price(ticket_type: &TicketType) -> laravel::Result<Money> {
    Ok(ticket_type
        .current_price()
        .await?
        .ok_or_else(|| Error::NotOnSale {
            ticket_type: ticket_type.name.clone(),
        })?)
}
