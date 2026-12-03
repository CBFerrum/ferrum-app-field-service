//! Payment on site through the real Payments (N3, `FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its
//! own workspace): an invoiced work order's payment by link, made once and answered again while open, followed by
//! reading the payment on each of Payments' events (claimed once); cash on a manual account under Payments' grant, booked
//! once. The provider's side is a manual account here (a Payments Manager marks the money received), and a failure or a
//! reversed capture is what Payments writes and tells.

mod common;
use common::*;
use ferrum_kernel::{Ctx, KernelSettings};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();

/// Field Service with its connector with Payments.
fn with_payments() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    with(&["field_service_payments"])
}

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        let apps = [
            app!("erp", ferrum_app_erp),
            app!("payments", ferrum_app_payments),
            App { id: "field-service", packages: with_payments, register: ferrum_app_field_service::register, reports: ferrum_app_field_service::reports },
        ];
        let settings = KernelSettings { public_url: Some("https://ferrum.example.test".into()), ..Default::default() };
        Kit::boot_with(&database("FERRUM_FIELD_SERVICE_TEST_DATABASE_URL"), &apps, Vec::new(), settings).await
    })
    .await
}

/// A person at a screen who has just shown it is them (money is decided there).
async fn stepped(shop: &Shop, of: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    let c = shop.k.request_ctx_as(of.tenant, of.user, None, "it".into(), &entry, true).await.expect("at a screen");
    Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(chrono::Utc::now()), staff: true }, ..c }
}

struct World {
    shop: Shop,
    admin: Ctx,
    cashier: Ctx,
    cash: Uuid,
}

/// The firm with Payments: two manual accounts in its currency (the on-site one for pay links, and one for cash) named in
/// Field Service Settings, and a Payments Manager.
async fn world(slug: &str) -> World {
    let shop = Shop::open_in(kit().await, &["field_service", "payments", "field_service_payments"], slug).await;
    let admin = stepped(&shop, &shop.admin).await;
    let gbp = uid(&shop.list(&shop.admin, "Currency", json!({"code": "GBP"})).await[0]);
    let bank = uid(&shop.list(&shop.admin, "Account", json!({"account_name": "Primary Bank", "company": shop.company.to_string()})).await[0]);
    let account = |name: &'static str| {
        let (shop, admin) = (&shop, &admin);
        async move {
            uid(&shop
                .insert(
                    admin,
                    "PaymentAccount",
                    json!({"account_name": name, "company": shop.company.to_string(), "currency": gbp.to_string(), "capture": "Automatic",
                           "clearing_account": bank.to_string(), "default_customer": shop.acme.to_string(), "instructions": "Pay to account 12345"}),
                )
                .await)
        }
    };
    let on_site = account("On site").await;
    let cash = account("Cash").await;
    ferrum_testkit::run_jobs(&shop.k).await;
    shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"fsp_payment_account": on_site.to_string(), "fsp_cash_account": cash.to_string()}))
        .await;
    let cashier = stepped(&shop, &shop.ws.user(&format!("cashier@{slug}.test"), &["Payments Manager"]).await).await;
    World { shop, admin, cashier, cash }
}

impl World {
    /// The completed, invoiced job of `pricebook_it`: its invoice totals 155.07.
    async fn invoiced(&self) -> Uuid {
        let s = &self.shop;
        let task = |name: &'static str, price: &'static str| async move {
            uid(&s.insert(&s.manager, "ServiceTask", json!({"task_name": name, "item": s.labour_item.to_string(), "price": price})).await)
        };
        let (flush, fit) = (task("Power flush", "45.50").await, task("Fit valve", "19.99").await);
        let wo = s.job(json!({"contact_email": "pat@acme.test", "contact_name": "Pat Morgan"})).await;
        s.on_site(wo, 9).await;
        s.update(
            &s.alice_u,
            "ServiceWorkOrder",
            wo,
            json!({"tasks": [{"task": flush.to_string(), "qty": "2"}, {"task": fit.to_string(), "qty": "3"}], "expenses": [{"expense_type": "Parking", "amount": "4.10"}]}),
        )
        .await;
        s.act(&s.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        s.act(&s.manager, "ServiceWorkOrder", wo, "create_invoice", json!({})).await;
        wo
    }

    async fn take(&self, wo: Uuid, params: Value) -> Value {
        self.shop.act(&self.shop.alice_u, "ServiceWorkOrder", wo, "take_payment", params).await
    }

    async fn state(&self, wo: Uuid) -> Value {
        self.shop.get("ServiceWorkOrder", wo).await["fsp_payment_status"].clone()
    }

    async fn deliver(&self) {
        ferrum_testkit::run_jobs(&self.shop.k).await;
        while self.shop.k.dispatch_outbox_once().await.expect("dispatch") > 0 {}
    }

    /// The money received on a manual account, as a Payments Manager marks it.
    async fn received(&self, payment: Uuid, amount: &str) {
        self.shop
            .k
            .run_action(&self.cashier, "PaymentIntent", payment, "mark_received", json!({"amount": amount, "reference": "TRF-1"}))
            .await
            .expect("marked");
        self.deliver().await;
    }

    /// What Payments writes and tells of a payment that moved by itself (a failure, a reversed capture).
    async fn moved(&self, payment: Uuid, wo: Uuid, status: &str, topic: &str) {
        self.shop.exec(&format!("update e_payment_intent set status = '{status}' where tenant_id = $1 and id = $2"), payment).await;
        self.told(payment, wo, topic).await;
    }

    /// Payments' event about `payment` of `wo`: ids and a status hint.
    async fn told(&self, payment: Uuid, wo: Uuid, topic: &str) {
        let mut tx = self.shop.k.db.tenant_tx(self.shop.ws.tenant).await.unwrap();
        let payload = json!({"intent": payment.to_string(), "source_entity": "ServiceWorkOrder", "source_id": wo.to_string(), "purpose": "on-site", "status": "Captured"});
        ferrum_kernel::outbox::enqueue(&mut tx, self.shop.ws.tenant, &format!("payments.{topic}"), Some("PaymentIntent"), Some(payment), payload)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        self.deliver().await;
    }

    async fn payments_of(&self, wo: Uuid) -> i64 {
        self.shop.count("select count(*) from e_payment_intent where tenant_id = $1 and source_entity = 'ServiceWorkOrder' and source_id = $2::text", wo).await
    }

    /// The operation of an action the connector adds to the work order, by its id in the catalog.
    fn capability(&self, action: &str) -> String {
        ["field_service_payments", "field_service"]
            .iter()
            .map(|p| format!("{p}.service_work_order.{action}"))
            .find(|id| self.shop.k.capability(&self.shop.admin, id).is_ok())
            .unwrap_or_else(|| panic!("no operation {action} on the work order"))
    }
}

fn pid(v: &Value) -> Uuid {
    v.as_str().and_then(|x| x.parse().ok()).unwrap_or_else(|| panic!("not an id: {v}"))
}

#[test]
fn a_work_order_paid_by_link_once() {
    run(async {
        let w = world("pay1").await;
        let wo = w.invoiced().await;
        let took = w.take(wo, json!({})).await;
        let payment = pid(&took["payment"]);
        let p = w.shop.get("PaymentIntent", payment).await;
        assert_eq!((dec(&p["amount"]), p["source_entity"].clone(), p["purpose"].clone()), (dec(&json!("155.07")), json!("ServiceWorkOrder"), json!("on-site")));
        assert!(took["pay_url"].as_str().is_some_and(|u| !u.is_empty()), "{took}");
        assert_eq!(w.state(wo).await, json!("Awaiting Payment"));
        w.received(payment, "155.07").await;
        assert_eq!(w.state(wo).await, json!("Paid"), "read from the payment after Payments' event");
        // The capture event delivered again: claimed once, nothing moves.
        let event = w
            .shop
            .count("select max(id) from outbox where tenant_id = $1 and topic = 'payments.intent_captured' and payload->>'intent' = $2::text", payment)
            .await;
        let mut tx = w.shop.k.db.tenant_tx(w.shop.ws.tenant).await.unwrap();
        sqlx::query("update outbox set processed_at = null, attempts = 0, available_at = now() where tenant_id = $1 and id = $2")
            .bind(w.shop.ws.tenant)
            .bind(event)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        w.deliver().await;
        let mut tx = w.shop.k.db.tenant_tx(w.shop.ws.tenant).await.unwrap();
        let duplicates: i32 =
            sqlx::query_scalar("select duplicates from event_receipt where tenant_id = $1 and consumer = 'field_service.payments' and event_id = $2")
                .bind(w.shop.ws.tenant)
                .bind(event)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(duplicates, 1, "the second delivery is a duplicate");
        assert_eq!(w.state(wo).await, json!("Paid"));
    });
}

#[test]
fn an_open_link_is_answered_again_not_replaced() {
    run(async {
        let w = world("pay2").await;
        let wo = w.invoiced().await;
        let first = w.take(wo, json!({})).await;
        let again = w.take(wo, json!({})).await;
        assert_eq!((again["payment"].clone(), again["sent"].clone()), (first["payment"].clone(), json!(false)));
        assert_eq!(w.payments_of(wo).await, 1);
    });
}

#[test]
fn a_failed_payment_is_followed_by_a_new_one() {
    run(async {
        let w = world("pay3").await;
        let wo = w.invoiced().await;
        let first = pid(&w.take(wo, json!({})).await["payment"]);
        w.moved(first, wo, "Failed", "intent_failed").await;
        assert_eq!(w.state(wo).await, json!("Failed"));
        let second = pid(&w.take(wo, json!({})).await["payment"]);
        assert_ne!(second, first);
        assert_eq!(w.payments_of(wo).await, 2);
        let key = format!("field-service:on-site:{wo}:2");
        let mut tx = w.shop.k.db.tenant_tx(w.shop.ws.tenant).await.unwrap();
        let asked: i64 =
            sqlx::query_scalar("select count(*) from logic_effect where tenant_id = $1 and capability = 'payments.payment_intent.create' and effect_key = $2")
                .bind(w.shop.ws.tenant)
                .bind(&key)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(asked, 1, "the second attempt under its own key: {key}");
    });
}

#[test]
fn cash_needs_the_grant_and_is_booked_once() {
    run(async {
        let w = world("pay4").await;
        let wo = w.invoiced().await;
        let cash = json!({"amount": "155.07", "reference": "R-1"});
        let refused = w.shop.try_act(&w.shop.alice_u, "ServiceWorkOrder", wo, "record_cash", cash.clone()).await;
        assert!(format!("{refused:?}").contains("grant"), "Payments' own words: {refused:?}");
        assert_eq!(w.payments_of(wo).await, 0, "the whole action rolled back, the payment with it");
        let grant = json!({"app": "field-service", "may": "Record Money Received", "account": w.cash.to_string(), "up_to": "1000", "per_day": "5000"});
        w.shop.insert(&w.admin, "PaymentGrant", grant).await;
        let input = json!({"id": wo.to_string(), "params": cash});
        let op = w.capability("record_cash");
        let done = w.shop.invoke(&w.shop.alice_u, &op, input.clone(), Some("cash-1")).await.expect("recorded").result;
        assert_eq!((done["status"].clone(), dec(&done["captured_amount"])), (json!("Captured"), dec(&json!("155.07"))));
        assert_eq!(w.state(wo).await, json!("Paid"));
        w.deliver().await;
        let entries = || w.shop.count("select count(*) from e_payment_entry where tenant_id = $1 and docstatus = 1 and $2::uuid is not null", Uuid::nil());
        assert_eq!(entries().await, 1, "one payment entry in ERP");
        let again = w.shop.invoke(&w.shop.alice_u, &op, input, Some("cash-1")).await.expect("the same key answers the first");
        assert!(again.repeated, "a repeat under the key");
        w.deliver().await;
        assert_eq!((w.payments_of(wo).await, entries().await), (1, 1), "nothing more is booked");
    });
}

#[test]
fn cash_cannot_exceed_what_is_owed() {
    run(async {
        let w = world("pay5").await;
        let wo = w.invoiced().await;
        let over = w.shop.try_act(&w.shop.alice_u, "ServiceWorkOrder", wo, "record_cash", json!({"amount": "200.00", "reference": "R-2"})).await;
        refused(over, "invalid", "more than the 155.07 owed");
    });
}

#[test]
fn an_event_of_another_payment_changes_nothing() {
    run(async {
        let w = world("pay6").await;
        let wo = w.invoiced().await;
        w.take(wo, json!({})).await;
        w.told(Uuid::now_v7(), wo, "intent_captured").await;
        assert_eq!(w.state(wo).await, json!("Awaiting Payment"));
    });
}

#[test]
fn a_reversed_capture_is_unpaid_again() {
    run(async {
        let w = world("pay7").await;
        let wo = w.invoiced().await;
        let payment = pid(&w.take(wo, json!({})).await["payment"]);
        w.received(payment, "155.07").await;
        assert_eq!(w.state(wo).await, json!("Paid"));
        w.moved(payment, wo, "Processing", "intent_capture_reversed").await;
        assert_eq!(w.state(wo).await, json!("Awaiting Payment"), "read: the payment is Processing again");
    });
}

#[test]
fn the_link_is_sent_by_the_template() {
    run(async {
        let w = world("pay8").await;
        let wo = w.invoiced().await;
        let took = w.take(wo, json!({"send": true})).await;
        assert_eq!(took["sent"], json!(true));
        let sent = w
            .shop
            .count("select count(*) from message_send where tenant_id = $1 and record_id = $2 and template = 'field_service_payments.pay_link' and channel = 'email'", wo)
            .await;
        assert_eq!(sent, 1);
    });
}

#[test]
fn without_payments_there_is_no_button() {
    run(async {
        let shop = Shop::open_in(kit().await, &["field_service"], "pay9").await;
        let entity = shop.admin.schema.entity("ServiceWorkOrder").unwrap();
        assert!(entity.field("fsp_payment").is_none(), "no connector field");
        assert!(!entity.def.actions.iter().any(|a| a.name == "take_payment" || a.name == "record_cash"), "no action");
    });
}
