//! The customer signs the work report in person through the real Sign (S11-C7b, `FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`,
//! emptied first; each test its own workspace), with a stand-in PDF service: one request per attempt, made as the
//! technician who hosts it, the signing page opened once Sign has sent it, and Sign's end heard for the request the work
//! order waits on only. Sign's own sealing is Sign's tests': here Sign's end of a request is what it writes (the request's
//! record and its `sign.request_*` event), as CRM's suite does it.

mod common;
use common::*;
use ferrum_kernel::{Ctx, KernelSettings};
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();

/// Field Service with its connector with Sign.
fn with_sign() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    with(&["field_service_sign"])
}

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        let apps = [
            app!("erp", ferrum_app_erp),
            app!("sign", ferrum_app_sign),
            App { id: "field-service", packages: with_sign, register: ferrum_app_field_service::register, reports: ferrum_app_field_service::reports },
        ];
        let settings =
            KernelSettings { public_url: Some("https://ferrum.example.test".into()), pdf_url: Some(fake_pdf_renderer().await), ..Default::default() };
        Kit::boot_with(&database("FERRUM_FIELD_SERVICE_TEST_DATABASE_URL"), &apps, Vec::new(), settings).await
    })
    .await
}

/// A PDF service standing in for Gotenberg: every page it is sent comes back as a two-page PDF.
async fn fake_pdf_renderer() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                if buf.len() >= end + 4 + len {
                    break;
                }
            }
            let body = pdf("Work report", 2);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        }
    });
    format!("http://{addr}")
}

/// A PDF of `pages` letter-size pages.
fn pdf(label: &str, pages: i64) -> Vec<u8> {
    use lopdf::{Dictionary, Document, Object, Stream};
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let mut kids = vec![];
    for i in 0..pages {
        let content = doc.add_object(Stream::new(Dictionary::new(), format!("BT 72 720 Td ({label}, page {}) Tj ET", i + 1).into_bytes()));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", pages_id);
        page.set("Contents", content);
        page.set("MediaBox", vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]);
        kids.push(Object::Reference(doc.add_object(page)));
    }
    let mut tree = Dictionary::new();
    tree.set("Type", Object::Name(b"Pages".to_vec()));
    tree.set("Count", pages);
    tree.set("Kids", kids);
    doc.objects.insert(pages_id, Object::Dictionary(tree));
    let mut catalog = Dictionary::new();
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", pages_id);
    let catalog = doc.add_object(catalog);
    doc.trailer.set("Root", catalog);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn file_of(v: &Value) -> Uuid {
    v.as_str().and_then(|u| u.rsplit('/').next()).and_then(|f| f.parse().ok()).unwrap_or_else(|| panic!("not a /files path: {v}"))
}

/// The firm with Sign, and a job of Acme's (contact Pat) with Alice on site.
async fn world(slug: &str) -> (Shop, Uuid) {
    let shop = Shop::open_in(kit().await, &["field_service", "sign", "field_service_sign"], slug).await;
    shop.insert(&shop.admin, "SignSettings", json!({"sender_name": "Service Ltd"})).await;
    let wo = shop.job(json!({"contact_email": "pat@acme.test", "contact_name": "Pat Morgan"})).await;
    shop.on_site(wo, 9).await;
    (shop, wo)
}

async fn sign_off(shop: &Shop, wo: Uuid, who: &str) -> Uuid {
    let out = shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "sign_off", json!({"signer_name": who})).await;
    assert_eq!(out["sign_off"], json!("Out for Signature"));
    out["sign_request"].as_str().unwrap().parse().unwrap()
}

/// Sign's upkeep: a request made with `send_on_create` is sent.
async fn sign_upkeep(shop: &Shop) {
    ferrum_app_sign::maintenance(&shop.k, shop.ws.tenant).await.expect("Sign's upkeep");
    ferrum_testkit::run_jobs(&shop.k).await;
}

/// What Sign does when a request ends: the request's own record (and for a signature its sealed PDF, kept with Sign's
/// records) and the event a caller hears it by. The sealed file's id.
async fn sign_ends(shop: &Shop, request: Uuid, wo: Uuid, status: &str) -> Option<Uuid> {
    let system = Ctx::system(shop.ws.tenant, shop.k.registry.schema(shop.ws.tenant).await.unwrap());
    let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
    let mut sealed = None;
    let mut values = json!({"status": status});
    if status == "Completed" {
        let made = shop.k.store_file(&system, Some(("SignRequest", request)), "sealed.pdf", "application/pdf", &pdf("Sealed", 3)).await.unwrap();
        sealed = Some(made["url"].clone());
        values = json!({"status": status, "sealed_document": made["url"], "sealed_sha256": "0".repeat(64), "completed_at": chrono::Utc::now().to_rfc3339()});
    }
    shop.k.set_values_tx(&system, &mut tx, "SignRequest", request, obj(values)).await.unwrap();
    let topic = format!("sign.request_{}", status.to_lowercase());
    let payload = json!({"request": request.to_string(), "number": "SIGN-1", "status": status, "reference_entity": "ServiceWorkOrder",
                         "reference_id": wo.to_string(), "sealed_document": sealed, "documents": []});
    ferrum_kernel::outbox::enqueue(&mut tx, shop.ws.tenant, &topic, Some("SignRequest"), Some(request), payload).await.unwrap();
    tx.commit().await.unwrap();
    while shop.k.dispatch_outbox_once().await.expect("dispatch") > 0 {}
    sealed.map(|s| file_of(&s))
}

async fn requests(shop: &Shop, wo: Uuid) -> i64 {
    shop.count("select count(*) from e_sign_request where tenant_id = $1 and reference_id = $2::text", wo).await
}

#[test]
fn the_customer_signs_in_person() {
    run(async {
        let (shop, wo) = world("so1").await;
        let request = sign_off(&shop, wo, "Asha Rao").await;
        let r = shop.get("SignRequest", request).await;
        assert_eq!((r["reference_entity"].clone(), r["reference_id"].clone()), (json!("ServiceWorkOrder"), json!(wo.to_string())));
        assert_eq!(r["signers"].as_array().map(Vec::len), Some(1));
        assert_eq!(r["signers"][0]["delivery"], json!("In Person"));
        assert_eq!(shop.get("ServiceWorkOrder", wo).await["fss_status"], json!("Out for Signature"));
        let early = shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "sign_off_link", json!({"checked_identity": true})).await;
        assert_eq!(early["ready"], json!(false), "Sign has not sent it yet: {early}");
        sign_upkeep(&shop).await;
        let link = shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "sign_off_link", json!({"checked_identity": true})).await;
        assert_eq!(link["ready"], json!(true), "{link}");
        assert!(link["url"].as_str().is_some_and(|u| !u.is_empty()), "{link}");
        assert_eq!(shop.get("SignRequest", request).await["signers"][0]["hosted_by"], json!(shop.alice_u.email), "the technician hosted it");
        sign_ends(&shop, request, wo, "Completed").await;
        let d = shop.get("ServiceWorkOrder", wo).await;
        assert_eq!((d["fss_status"].clone(), d["signed_by"].clone()), (json!("Signed"), json!("Asha Rao")));
        assert!(d["fss_signed_document"].is_string(), "{d:?}");
    });
}

#[test]
fn a_signed_work_order_completes_without_a_drawn_signature() {
    run(async {
        let (shop, wo) = world("so2").await;
        shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"require_signature": true})).await;
        let early = shop.try_act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        refused(early, "invalid", "the customer's signature is required to complete the work order");
        let request = sign_off(&shop, wo, "Asha Rao").await;
        sign_ends(&shop, request, wo, "Completed").await;
        // through_sign: no drawn signature is asked once Sign's completion was heard.
        let done = shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        assert_eq!(done["status"], json!("Completed"));
    });
}

#[test]
fn sign_off_makes_one_request_per_attempt() {
    run(async {
        let (shop, wo) = world("so3").await;
        let first = sign_off(&shop, wo, "Asha Rao").await;
        let again = shop.try_act(&shop.alice_u, "ServiceWorkOrder", wo, "sign_off", json!({"signer_name": "Asha Rao"})).await;
        let said = format!("{again:?}");
        assert!(again.is_err() && (said.contains("a sign-off is already out") || said.contains("not available")), "{said}");
        assert_eq!(requests(&shop, wo).await, 1, "no second request while one is out");
        sign_ends(&shop, first, wo, "Declined").await;
        let d = shop.get("ServiceWorkOrder", wo).await;
        assert_eq!(d["fss_status"], json!("Declined"));
        assert!(d["fss_note"].as_str().is_some_and(|n| n.contains("declined")), "{d:?}");
        // A new attempt names the one before it: a second request.
        let second = sign_off(&shop, wo, "Asha Rao").await;
        assert_ne!(second, first);
        assert_eq!(requests(&shop, wo).await, 2);
    });
}

#[test]
fn only_the_request_the_work_order_waits_on_is_heard() {
    run(async {
        let (shop, wo) = world("so4").await;
        let first = sign_off(&shop, wo, "Asha Rao").await;
        sign_ends(&shop, first, wo, "Declined").await;
        let second = sign_off(&shop, wo, "Asha Rao").await;
        // The first request signs after all: the work order waits on the second, and nothing moves.
        sign_ends(&shop, first, wo, "Completed").await;
        let d = shop.get("ServiceWorkOrder", wo).await;
        assert_eq!(
            (d["fss_status"].clone(), d["fss_signed_document"].clone(), d["fss_request"].clone()),
            (json!("Out for Signature"), Value::Null, json!(second.to_string()))
        );
        sign_ends(&shop, second, wo, "Completed").await;
        let copy = file_of(&shop.get("ServiceWorkOrder", wo).await["fss_signed_document"]);
        // The same end heard again: no second copy.
        sign_ends(&shop, second, wo, "Completed").await;
        assert_eq!(file_of(&shop.get("ServiceWorkOrder", wo).await["fss_signed_document"]), copy);
        assert_eq!(
            shop.count(
                "select count(*) from file_object where tenant_id = $1 and entity = 'ServiceWorkOrder' and record_id = $2 and file_name = 'sealed.pdf'",
                wo
            )
            .await,
            1
        );
    });
}

#[test]
fn the_system_cannot_host_a_signing() {
    run(async {
        let (shop, wo) = world("so5").await;
        let system = Ctx::system(shop.ws.tenant, shop.k.registry.schema(shop.ws.tenant).await.unwrap());
        let made = shop.try_act(&system, "ServiceWorkOrder", wo, "sign_off", json!({"signer_name": "Asha Rao"})).await;
        refused(made, "forbidden", "a customer signs in person with a signed-in person hosting: the system cannot");
        sign_off(&shop, wo, "Asha Rao").await;
        let link = shop.try_act(&system, "ServiceWorkOrder", wo, "sign_off_link", json!({"checked_identity": true})).await;
        refused(link, "forbidden", "a customer signs in person with a signed-in person hosting: the system cannot");
    });
}

#[test]
fn the_host_must_say_they_checked() {
    run(async {
        let (shop, wo) = world("so6").await;
        sign_off(&shop, wo, "Asha Rao").await;
        let link = shop.try_act(&shop.alice_u, "ServiceWorkOrder", wo, "sign_off_link", json!({"checked_identity": false})).await;
        refused(link, "invalid", "say that you checked who is signing");
    });
}

#[test]
fn withdrawing_voids_the_request() {
    run(async {
        let (shop, wo) = world("so7").await;
        let request = sign_off(&shop, wo, "Asha Rao").await;
        sign_upkeep(&shop).await;
        let out = shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "withdraw_sign_off", json!({})).await;
        assert_eq!(out["sign_off"], json!("Out for Signature"), "Voided arrives by Sign's event");
        while shop.k.dispatch_outbox_once().await.expect("dispatch") > 0 {}
        assert_eq!(shop.get("SignRequest", request).await["status"], json!("Voided"));
        assert_eq!(shop.get("ServiceWorkOrder", wo).await["fss_status"], json!("Voided"));
        // A new sign-off is offered again.
        sign_off(&shop, wo, "Asha Rao").await;
    });
}

#[test]
fn without_sign_the_drawn_signature_is_still_asked() {
    run(async {
        let shop = Shop::open_in(kit().await, &["field_service"], "so8").await;
        shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"require_signature": true})).await;
        let entity = shop.admin.schema.entity("ServiceWorkOrder").unwrap();
        assert!(entity.field("fss_status").is_none(), "no connector field");
        assert!(!entity.def.actions.iter().any(|a| a.name == "sign_off"), "no sign-off action");
        let wo = shop.job(json!({})).await;
        shop.on_site(wo, 9).await;
        let early = shop.try_act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        refused(early, "invalid", "the customer's signature is required to complete the work order");
    });
}
