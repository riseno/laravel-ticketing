use laravel::db::{self, Value};
use laravel::model::Model;

use crate::{Hold, HoldRecord, HoldStatus, Order, Ticket, TicketStatus};

/// The key of a user model: the `u64` that `laravel new` generates, or an `i64`. The ticketing
/// tables keep it as an `i64`.
///
/// ```
/// use laravel_ticketing::UserKey;
///
/// assert_eq!(42_u64.to_i64(), 42);
/// assert_eq!(42_i64.to_i64(), 42);
/// ```
pub trait UserKey: Copy + Send + Sync + 'static + private::Sealed {
    /// The key as the ticketing tables keep it.
    fn to_i64(self) -> i64;
}

impl UserKey for i64 {
    fn to_i64(self) -> i64 {
        self
    }
}

// A bijection, so a key past `i64::MAX`, which no database's sequence reaches, still names one
// user...
impl UserKey for u64 {
    fn to_i64(self) -> i64 {
        self.cast_signed()
    }
}

mod private {
    pub trait Sealed {}
    impl Sealed for i64 {}
    impl Sealed for u64 {}
}

/// The application's user, as a buyer and holder of tickets. Implement it with an empty `impl`,
/// for a user keyed by the `u64` that `laravel new` generates or by an `i64`:
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_ticketing::HasTickets;
///
/// #[model]
/// pub struct User {
///     pub id: u64,
///     pub email: String,
/// }
///
/// impl HasTickets for User {}
/// ```
///
/// The package's rows name the user by [`ticketing_id`](Self::ticketing_id), an `i64`, so compare
/// a hold's or a ticket's `user_id` with that: `hold.user_id == Some(user.ticketing_id())`.
pub trait HasTickets: Model<Key: UserKey> {
    /// The address Stripe's checkout fills in: the `email` column. Override it when the address
    /// lives elsewhere.
    ///
    /// ```no_run
    /// # fn example(user: impl laravel_ticketing::HasTickets) {
    /// let email = user.ticketing_email();
    /// # }
    /// ```
    fn ticketing_email(&self) -> Option<String> {
        let field = Self::META
            .columns
            .iter()
            .find(|field| field.name == "email")?;
        match (field.value)(self) {
            Value::Text(Some(text)) => Some(text.into_owned()),
            _ => None,
        }
    }

    /// The user's id, as the ticketing tables store it: what a hold's, an order's and a ticket's
    /// `user_id` hold, whether the model's key is an `i64` or a `u64`.
    ///
    /// ```no_run
    /// # fn example(user: impl laravel_ticketing::HasTickets, hold: laravel_ticketing::Hold) {
    /// let theirs = hold.user_id == Some(user.ticketing_id());
    /// # }
    /// ```
    fn ticketing_id(&self) -> i64 {
        Self::META.key.get(self).to_i64()
    }

    /// The user's tickets that admit someone, not refunded or cancelled, oldest first: a query,
    /// as a relation's is.
    ///
    /// ```no_run
    /// # async fn example(user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// for ticket in user.tickets().get().await? {
    ///     println!("{}", ticket.qr_code()?);
    /// }
    /// # Ok(()) }
    /// ```
    fn tickets(&self) -> db::Builder<Ticket> {
        Ticket::query()
            .filter(
                Ticket::user_id.eq(self.ticketing_id()) & Ticket::status.eq(TicketStatus::Valid),
            )
            .order_by(Ticket::id)
    }

    /// The user's active holds, waitlist offers among them, oldest first, ready to check out: not
    /// a query, as each is a [`Hold`] around its row. A hold of a bundle is listed once, by the
    /// first of its [`parts`](HoldRecord::parts).
    ///
    /// ```no_run
    /// # async fn example(user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// for hold in user.holds().await? {
    ///     println!("{} until {}", hold.quantity, hold.expires_at);
    /// }
    /// # Ok(()) }
    /// ```
    fn holds(&self) -> impl Future<Output = laravel::Result<Vec<Hold>>> + Send {
        let user = self.ticketing_id();
        async move {
            Ok(HoldRecord::query()
                .filter(HoldRecord::user_id.eq(user) & HoldRecord::status.eq(HoldStatus::Active))
                .filter(crate::models::hold::firsts())
                .order_by(HoldRecord::id)
                .get()
                .await?
                .into_iter()
                .map(Hold::unpaid)
                .collect())
        }
    }

    /// The user's orders, newest first: a query, as a relation's is.
    ///
    /// ```no_run
    /// # async fn example(user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let orders = user.orders().get().await?;
    /// # Ok(()) }
    /// ```
    fn orders(&self) -> db::Builder<Order> {
        Order::query()
            .filter(Order::user_id.eq(self.ticketing_id()))
            .order_by(Order::id.desc())
    }
}
