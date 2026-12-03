//! The public pages serve a signed-in customer exactly as they serve anyone (S4-P4: a session on a site host reaches
//! the page with its person; the link and the form are the right, not the session). `FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`,
//! emptied first; each test its own workspace.

mod common;
use common::*;
use ferrum_kernel::{Ctx, SiteRequest, SiteResponse};
use serde_json::{Map, Value, json};

async fn call(shop: &Shop, user: Option<Ctx>, method: &str, path: &str, body: Value) -> ferrum_kernel::Result<SiteResponse> {
    let site = shop.k.hooks.site("field_service").expect("the site is mounted").clone();
    let mut headers = Map::new();
    headers.insert("accept".into(), json!("application/json"));
    let req = SiteRequest {
        tenant: shop.ws.tenant,
        user,
        method: method.into(),
        path: path.into(),
        query: Map::new(),
        headers,
        body: if body.is_null() { Vec::new() } else { body.to_string().into_bytes() },
        client_ip: "203.0.113.7".into(),
    };
    site.handle(&shop.k, req).await
}

fn json_of(r: &SiteResponse) -> Value {
    serde_json::from_slice(&r.body).expect("json")
}

/// The same answer but for what is made fresh each time (the number, the link, its expiry).
fn shape(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    keys.sort();
    keys
}

#[test]
fn the_request_form_answers_a_signed_in_customer_as_anyone() {
    run(async {
        let shop = Shop::open("pu1").await;
        shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"public_requests": true})).await;
        let ann = shop.portal("ann@acme.test", &["Service Customer"]).await;
        let form = |who: &str, subject: &str| json!({"subject": subject, "contact_name": who, "contact_email": format!("{who}@elsewhere.test")});
        let anonymous = call(&shop, None, "POST", "/requests", form("zed", "No heat")).await.expect("anyone files a request");
        let signed_in = call(&shop, Some(ann.clone()), "POST", "/requests", form("kim", "No hot water")).await.expect("so does a signed-in customer");
        assert_eq!((anonymous.status, signed_in.status), (201, 201));
        assert_eq!(shape(&json_of(&anonymous)), shape(&json_of(&signed_in)));
        // The request is the form's, not the session's: it names the address typed, made as the system, not as her.
        let made = shop.list(&shop.admin, "ServiceRequest", json!({"subject": "No hot water"})).await;
        assert_eq!((made.len(), made[0]["contact_email"].as_str(), made[0]["source"].as_str()), (1, Some("kim@elsewhere.test"), Some("Customer Portal")));
    });
}

#[test]
fn a_tracking_link_answers_the_same_with_and_without_a_session() {
    run(async {
        let shop = Shop::open("pu2").await;
        shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"public_requests": true})).await;
        let ann = shop.portal("ann@acme.test", &["Service Customer"]).await;
        let filed = call(&shop, None, "POST", "/requests", json!({"subject": "Leak", "contact_name": "Zed", "contact_email": "zed@elsewhere.test"}))
            .await
            .expect("filed");
        let path = json_of(&filed)["tracking_path"].as_str().expect("a path").to_string();
        let token = path.rsplit('/').next().expect("a token").to_string();
        let plain = call(&shop, None, "GET", &format!("/track/{token}"), Value::Null).await.expect("the link");
        let with_session = call(&shop, Some(ann.clone()), "GET", &format!("/track/{token}"), Value::Null).await.expect("the same link, signed in");
        assert_eq!((plain.status, plain.body.clone()), (with_session.status, with_session.body.clone()));
        // A wrong link is just as unknown to her as to anyone, and a session is not a link.
        let bad = call(&shop, Some(ann), "GET", "/track/not-a-token", Value::Null).await;
        assert_eq!(bad.map(|r| r.status).unwrap_or(404), 404);
    });
}
