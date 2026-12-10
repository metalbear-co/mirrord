//! A small shop, for demos where a local process changes how a cart is priced while the cart stays
//! in the deployed backend.
//!
//! The cart is the shop's only state, and it lives in the memory of the process that serves the
//! `/shop/store` routes. The routes a client calls, `/shop/checkout` and `/shop/cart`, never touch
//! that memory. They reach the cart over HTTP at the cart store's URL, which by default is this
//! backend's own port on loopback.
//!
//! With `demo/ecs/mirrord.json`, a local backend makes that request from the target, so the
//! deployed backend answers it. A request that a session routes to the local backend is then
//! priced by the local code from the cart that the deployed backend holds, while a client outside
//! the session sees the same cart priced by the deployed code. Where a loopback request from the
//! local backend stays local, `DEMO_CART_STORE_URL` must name the deployed backend instead.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize};

use crate::AppState;

/// What every order pays for delivery, in cents.
const DELIVERY_CENTS: u64 = 600;

/// The shop's state and its way to the cart store.
#[derive(Clone)]
pub(crate) struct Shop {
    /// The cart that the `/shop/store` routes serve.
    cart: Arc<Mutex<Cart>>,

    /// Base URL of the backend whose `/shop/store` routes hold the cart.
    store_url: String,

    client: reqwest::Client,
}

impl Shop {
    pub(crate) fn new(store_url: String, timeout: Duration) -> Self {
        Self {
            cart: Arc::new(Mutex::new(Cart::starter())),
            store_url,
            client: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .expect("client should build"),
        }
    }

    fn store_cart_url(&self) -> String {
        format!("{}/shop/store/cart", self.store_url)
    }

    /// Sends a request to the cart store, and prices the cart it answers with.
    async fn checkout(&self, request: RequestBuilder) -> Result<Json<Checkout>, StoreError> {
        let cart = request
            .send()
            .await?
            .error_for_status()?
            .json::<Cart>()
            .await?;

        Ok(Json(Checkout::price(&cart)))
    }
}

/// The cart store didn't answer a request with a cart.
struct StoreError(reqwest::Error);

impl From<reqwest::Error> for StoreError {
    fn from(error: reqwest::Error) -> Self {
        Self(error)
    }
}

impl IntoResponse for StoreError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_GATEWAY,
            format!("cart store request failed: {}", self.0),
        )
            .into_response()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Sku {
    Sourdough,
    Croissant,
    CoffeeBeans,
}

impl Sku {
    fn name(self) -> &'static str {
        match self {
            Self::Sourdough => "Sourdough loaf",
            Self::Croissant => "Butter croissant",
            Self::CoffeeBeans => "Coffee beans, 250 g",
        }
    }

    fn unit_cents(self) -> u64 {
        match self {
            Self::Sourdough => 1800,
            Self::Croissant => 450,
            Self::CoffeeBeans => 1400,
        }
    }
}

/// How many of each product a customer wants, in the order they first added them.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Cart {
    items: Vec<CartItem>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct CartItem {
    sku: Sku,
    quantity: u64,
}

impl Cart {
    /// The cart a new or reset store holds, so that a demo starts from a known total.
    fn starter() -> Self {
        Self {
            items: vec![CartItem {
                sku: Sku::Sourdough,
                quantity: 2,
            }],
        }
    }

    fn add(&mut self, sku: Sku) {
        match self.items.iter_mut().find(|item| item.sku == sku) {
            Some(item) => item.quantity += 1,
            None => self.items.push(CartItem { sku, quantity: 1 }),
        }
    }
}

#[derive(Debug, Deserialize)]
struct AddItem {
    sku: Sku,
}

/// A cart with its prices, as a client shows it.
#[derive(Debug, Serialize)]
struct Checkout {
    lines: Vec<CheckoutLine>,
    subtotal_cents: u64,
    delivery_cents: u64,
    discounts: Vec<Discount>,
    total_cents: u64,
}

#[derive(Debug, Serialize)]
struct CheckoutLine {
    sku: Sku,
    name: &'static str,
    quantity: u64,
    unit_cents: u64,
    total_cents: u64,
}

#[derive(Debug, Serialize)]
struct Discount {
    label: &'static str,
    amount_cents: u64,
}

impl Checkout {
    fn price(cart: &Cart) -> Self {
        let lines = cart
            .items
            .iter()
            .map(|item| CheckoutLine {
                sku: item.sku,
                name: item.sku.name(),
                quantity: item.quantity,
                unit_cents: item.sku.unit_cents(),
                total_cents: item.sku.unit_cents() * item.quantity,
            })
            .collect::<Vec<_>>();
        let subtotal_cents = lines.iter().map(|line| line.total_cents).sum::<u64>();

        let discounts = discounts(subtotal_cents);
        let discount_cents = discounts
            .iter()
            .map(|discount| discount.amount_cents)
            .sum::<u64>();

        Self {
            lines,
            subtotal_cents,
            delivery_cents: DELIVERY_CENTS,
            discounts,
            total_cents: (subtotal_cents + DELIVERY_CENTS).saturating_sub(discount_cents),
        }
    }
}

/// The discounts an order with this subtotal gets.
///
/// The shop gives none. A demo adds one here in a local backend, to show a session getting a
/// different total for the cart that everyone else sees.
fn discounts(_subtotal_cents: u64) -> Vec<Discount> {
    Vec::new()
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/shop/checkout", get(checkout))
        .route("/shop/cart", axum::routing::delete(reset_cart))
        .route("/shop/cart/items", post(add_item))
        .route("/shop/store/cart", get(store_cart).delete(store_reset_cart))
        .route("/shop/store/cart/items", post(store_add_item))
}

async fn checkout(State(AppState { shop, .. }): State<AppState>) -> impl IntoResponse {
    shop.checkout(shop.client.get(shop.store_cart_url())).await
}

async fn add_item(
    State(AppState { shop, .. }): State<AppState>,
    Json(item): Json<AddItem>,
) -> impl IntoResponse {
    let request = shop
        .client
        .post(format!("{}/items", shop.store_cart_url()))
        .json(&serde_json::json!({ "sku": item.sku }));

    shop.checkout(request).await
}

async fn reset_cart(State(AppState { shop, .. }): State<AppState>) -> impl IntoResponse {
    shop.checkout(shop.client.delete(shop.store_cart_url()))
        .await
}

async fn store_cart(State(AppState { shop, .. }): State<AppState>) -> Json<Cart> {
    Json(shop.cart.lock().expect("cart lock is not poisoned").clone())
}

async fn store_add_item(
    State(AppState { shop, .. }): State<AppState>,
    Json(item): Json<AddItem>,
) -> Json<Cart> {
    let mut cart = shop.cart.lock().expect("cart lock is not poisoned");
    cart.add(item.sku);

    Json(cart.clone())
}

async fn store_reset_cart(State(AppState { shop, .. }): State<AppState>) -> Json<Cart> {
    let mut cart = shop.cart.lock().expect("cart lock is not poisoned");
    *cart = Cart::starter();

    Json(cart.clone())
}
