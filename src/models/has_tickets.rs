use laravel::db::Value;
use laravel::model::Model;

use crate::{Hold, HoldRecord, HoldStatus, Order, Ticket, TicketStatus};

/// The application's user, as a buyer and holder of tickets. Implement it with an empty `impl`:
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_ticketing::HasTickets;
///
/// #[model]
/// pub struct User {
///     pub id: i64,
///     pub email: String,
/// }
///
/// impl HasTickets for User {}
/// ```
pub trait HasTickets: Model<Key = i64> {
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

    /// The user's id, as the ticketing tables store it.
    ///
    /// ```no_run
    /// # fn example(user: impl laravel_ticketing::HasTickets) {
    /// let id = user.ticketing_id();
    /// # }
    /// ```
    fn ticketing_id(&self) -> i64 {
        *Self::META.key.get(self)
    }

    /// The user's tickets that admit someone: not refunded or cancelled, oldest first.
    ///
    /// ```no_run
    /// # async fn example(user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// for ticket in user.tickets().await? {
    ///     println!("{}", ticket.qr_code()?);
    /// }
    /// # Ok(()) }
    /// ```
    fn tickets(&self) -> impl Future<Output = laravel::Result<Vec<Ticket>>> + Send {
        let user = self.ticketing_id();
        Ticket::query()
            .filter(Ticket::user_id.eq(user) & Ticket::status.eq(TicketStatus::Valid))
            .order_by(Ticket::id)
            .get()
    }

    /// The user's active holds, waitlist offers among them, oldest first. A hold of a bundle is
    /// listed once, by the first of its [`parts`](HoldRecord::parts).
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

    /// The user's orders, newest first.
    ///
    /// ```no_run
    /// # async fn example(user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let orders = user.orders().await?;
    /// # Ok(()) }
    /// ```
    fn orders(&self) -> impl Future<Output = laravel::Result<Vec<Order>>> + Send {
        let user = self.ticketing_id();
        Order::query()
            .filter(Order::user_id.eq(user))
            .order_by(Order::id.desc())
            .get()
    }
}
