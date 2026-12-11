use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, BelongsToMany, join_row, model};
use laravel::time::Timestamp;

use crate::{Error, Event, HoldRequest, Money, QuoteRequest, TicketType};

const ITEMS: &str = "ticketing_bundle_items";

/// Several ticket types sold together at one price: both days of a festival, a ticket and a
/// parking pass, dinner and a seat at the show. An add-on, such as parking or a T-shirt, is a
/// ticket type with a capacity of its own, so it's sold in a bundle, alone, or both.
///
/// [`hold`](Self::hold) holds every ticket type in it, or none, and checkout charges its price.
///
/// ```no_run
/// use laravel_ticketing::prelude::*;
///
/// # async fn example(concert: Event, saturday: TicketType, sunday: TicketType, parking: TicketType, user: impl HasTickets) -> laravel::Result<()> {
/// let weekend = concert.bundles().create().name("Weekend").price(Money::of("129.00", "USD")?).await?;
/// weekend.add(&saturday).await?;
/// weekend.add(&sunday).await?;
/// weekend.add(&parking).await?;
/// let hold = weekend.hold(2).for_user(&user).await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_bundles")]
#[non_exhaustive]
pub struct Bundle {
    pub id: i64,
    pub event_id: i64,
    pub name: String,
    /// What one bundle costs, whatever its ticket types cost alone.
    #[embed]
    pub price: Money,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub event: BelongsTo<Event>,
    /// Its ticket types, each with how many of it one bundle has: `joined()` reads them with
    /// their [`BundleItem`]s.
    #[belongs_to_many]
    pub ticket_types: BelongsToMany<TicketType, BundleItem>,
}

/// How many of a ticket type one [`Bundle`] has: the row that puts the ticket type in it.
///
/// ```no_run
/// # async fn example(weekend: laravel_ticketing::Bundle) -> laravel::Result<()> {
/// for ticket_type in weekend.ticket_types().joined().get().await? {
///     println!("{} × {}", ticket_type.join.quantity, ticket_type.name);
/// }
/// # Ok(()) }
/// ```
#[join_row(table = "ticketing_bundle_items")]
#[non_exhaustive]
pub struct BundleItem {
    /// How many of the ticket type one bundle has.
    pub quantity: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Bundle {
    /// Start holding `quantity` of the bundle: every ticket type in it, as many of each as the
    /// bundle has, times `quantity`. Awaiting it holds all of them or none, each as a hold of its
    /// ticket type would, with its limits, seats picked best first and the buyer's admission, and
    /// fails with the refusal of the first that can't be held, such as
    /// [`Error::SoldOut`] naming the ticket type that ran out. Checkout charges the bundle's
    /// price.
    ///
    /// ```no_run
    /// # async fn example(weekend: laravel_ticketing::Bundle, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let hold = weekend.hold(2).for_user(&user).await?;
    /// let checkout = hold.checkout().await?;
    /// # Ok(()) }
    /// ```
    pub const fn hold(&self, quantity: i64) -> HoldRequest<'_> {
        HoldRequest::of_bundle(self, quantity)
    }

    /// Start putting a ticket type of the bundle's event in it, one in each bundle unless it
    /// says. Putting a ticket type in again changes how many.
    ///
    /// ```no_run
    /// # async fn example(weekend: laravel_ticketing::Bundle, saturday: laravel_ticketing::TicketType, parking: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// weekend.add(&saturday).await?;
    /// weekend.add(&parking).quantity(2).await?;
    /// # Ok(()) }
    /// ```
    pub const fn add<'a>(&'a self, ticket_type: &'a TicketType) -> AddToBundle<'a> {
        AddToBundle {
            bundle: self,
            ticket_type,
            quantity: 1,
        }
    }

    /// Start pricing `quantity` of the bundle as checkout would now, without holding it: its
    /// price split across its ticket types, as a hold's is, each taxed at its rates, and the
    /// event's fees. It checks no stock or limits, so the hold can still refuse.
    ///
    /// ```no_run
    /// # async fn example(weekend: laravel_ticketing::Bundle) -> laravel::Result<()> {
    /// let quote = weekend.quote(2).with_promo("EARLY").await?;
    /// # Ok(()) }
    /// ```
    pub const fn quote(&self, quantity: i64) -> QuoteRequest<'_> {
        QuoteRequest::of_bundle(self, quantity)
    }

    /// Its ticket types, in id order, each with how many of it one bundle has, in one query.
    pub(crate) async fn contents(&self) -> laravel::Result<Vec<(TicketType, i64)>> {
        let contents = self
            .ticket_types()
            .joined()
            .query(|ticket_types| ticket_types.order_by(TicketType::id))
            .get()
            .await?;
        Ok(contents
            .into_iter()
            .map(|joined| (joined.model, joined.join.quantity))
            .collect())
    }

    pub(crate) fn invalid(&self, message: impl Into<String>) -> Error {
        Error::InvalidBundle {
            bundle: self.name.clone(),
            message: message.into(),
        }
    }
}

/// A ticket type being put in a bundle: [`Bundle::add`] starts it, and awaiting it puts it in.
///
/// ```no_run
/// # async fn example(weekend: laravel_ticketing::Bundle, parking: laravel_ticketing::TicketType) -> laravel::Result<()> {
/// weekend.add(&parking).quantity(2).await?;
/// # Ok(()) }
/// ```
#[must_use = "a ticket type is put in the bundle only when it's awaited"]
pub struct AddToBundle<'a> {
    bundle: &'a Bundle,
    ticket_type: &'a TicketType,
    quantity: i64,
}

impl AddToBundle<'_> {
    /// How many of the ticket type one bundle has, 1 unless it says.
    ///
    /// ```no_run
    /// # async fn example(family: laravel_ticketing::Bundle, child: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// family.add(&child).quantity(2).await?;
    /// # Ok(()) }
    /// ```
    pub const fn quantity(mut self, quantity: i64) -> Self {
        self.quantity = quantity;
        self
    }

    async fn run(self) -> laravel::Result<()> {
        let (bundle, ticket_type, quantity) = (self.bundle, self.ticket_type, self.quantity);
        if quantity < 1 {
            return Err(bundle
                .invalid(format!(
                    "a bundle has at least one of each ticket type in it, not {quantity}"
                ))
                .into());
        }
        if ticket_type.event_id != bundle.event_id {
            return Err(bundle
                .invalid(format!(
                    "{} is another event's; put the bundle's event's ticket types in it",
                    ticket_type.name
                ))
                .into());
        }
        if ticket_type.price.currency != bundle.price.currency {
            return Err(bundle
                .invalid(format!(
                    "{} is priced in {} and the bundle in {}; price them in one currency",
                    ticket_type.name, ticket_type.price.currency, bundle.price.currency
                ))
                .into());
        }
        let now = laravel::now().timestamp();
        db::table(ITEMS)
            .insert_or_ignore(values! {
                bundle_id: bundle.id,
                ticket_type_id: ticket_type.id,
                quantity: quantity,
                created_at: now,
                updated_at: now,
            })
            .await?;
        db::table(ITEMS)
            .filter(col("bundle_id").eq(bundle.id) & col("ticket_type_id").eq(ticket_type.id))
            .update(values! { quantity: quantity, updated_at: now })
            .await?;
        Ok(())
    }
}

impl<'a> IntoFuture for AddToBundle<'a> {
    type Output = laravel::Result<()>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}
