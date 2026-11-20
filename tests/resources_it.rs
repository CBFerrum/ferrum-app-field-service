//! Vehicles and tools booked with a visit (`FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own
//! workspace): a resource is never on two active visits at the same minute, whatever writes the rows.

mod common;
use chrono::{DateTime, Duration, Utc};
use common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

async fn resource(shop: &Shop, name: &str) -> Uuid {
    uid(&shop.insert(&shop.manager, "ServiceResource", json!({"resource_name": name, "kind": "Vehicle"})).await)
}

fn plan(tech: Uuid, start: DateTime<Utc>, resources: Option<&str>) -> Value {
    let mut v = json!({"technician": tech.to_string(), "start": iso(start), "duration_minutes": 60});
    if let Some(r) = resources {
        v["resources"] = json!(r);
    }
    v
}

async fn rows(shop: &Shop, appointment: Uuid) -> Vec<Value> {
    shop.get("ServiceAppointment", appointment).await["resources"].as_array().cloned().unwrap_or_default()
}

#[test]
fn a_visit_books_its_resources() {
    run(async {
        let shop = Shop::open("rs1").await;
        let van = resource(&shop, "Van 1").await;
        let wo = shop.job(json!({})).await;
        let r = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van.to_string()))).await;
        assert_eq!(r["resources"], json!([van.to_string()]));
        let held = rows(&shop, uid(&r["id"])).await;
        assert_eq!(held.len(), 1);
        let busy = "select count(*) from e_service_appointment__resources where tenant_id = $1 and resource = $2 and busy";
        assert_eq!(shop.count(busy, van).await, 1);
    });
}

#[test]
fn a_resource_is_not_booked_twice() {
    run(async {
        let shop = Shop::open("rs2").await;
        let van = resource(&shop, "Van 1").await.to_string();
        let first = shop.job(json!({})).await;
        let r = shop.act(&shop.dispatcher, "ServiceWorkOrder", first, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van))).await;
        let number = shop.get("ServiceAppointment", uid(&r["id"])).await["number"].as_str().unwrap().to_string();
        let second = shop.job(json!({})).await;
        let clash = shop.try_act(&shop.dispatcher, "ServiceWorkOrder", second, "schedule", plan(shop.bob, at(1, 9, 30), Some(&van))).await;
        refused(clash, "invalid", &number);
        shop.act(&shop.dispatcher, "ServiceWorkOrder", second, "schedule", plan(shop.bob, at(1, 10, 0), Some(&van))).await;
    });
}

#[test]
fn fifty_bookings_of_one_resource_keep_one() {
    run(async {
        let shop = Arc::new(Shop::open("rs3").await);
        let van = resource(&shop, "Cherry picker").await;
        let mut techs = Vec::new();
        for i in 0..50 {
            let email = format!("t{i}@rs3.test");
            shop.ws.user(&email, &["Technician"]).await;
            techs.push(uid(&shop.insert(&shop.manager, "Technician", json!({"technician_name": format!("Tech {i}"), "user_email": email})).await));
        }
        let mut jobs = Vec::new();
        for _ in 0..50 {
            jobs.push(shop.job(json!({})).await);
        }
        let gate = Arc::new(tokio::sync::Barrier::new(50));
        let tries: Vec<_> = jobs
            .iter()
            .zip(&techs)
            .map(|(job, tech)| {
                let (shop, gate, job, tech) = (shop.clone(), gate.clone(), *job, *tech);
                tokio::spawn(async move {
                    gate.wait().await;
                    shop.try_act(&shop.dispatcher, "ServiceWorkOrder", job, "schedule", plan(tech, at(1, 9, 0), Some(&van.to_string()))).await.is_ok()
                })
            })
            .collect();
        let mut won = 0;
        for t in tries {
            won += t.await.unwrap() as usize;
        }
        assert_eq!(won, 1, "fifty dispatchers, one cherry picker");
        let busy = "select count(*) from e_service_appointment__resources where tenant_id = $1 and resource = $2 and busy";
        assert_eq!(shop.count(busy, van).await, 1);
    });
}

#[test]
fn the_database_holds_it_without_the_app() {
    run(async {
        let shop = Shop::open("rs4").await;
        let van = resource(&shop, "Van 1").await;
        let wo = shop.job(json!({})).await;
        let r = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van.to_string()))).await;
        let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
        let sneak = sqlx::query(
            "insert into e_service_appointment__resources (tenant_id, id, parent_id, idx, resource, slot_start, slot_end, busy) values ($1, $2, $3, 9, $4, $5, $6, true)",
        )
        .bind(shop.ws.tenant)
        .bind(Uuid::now_v7())
        .bind(uid(&r["id"]))
        .bind(van)
        .bind(at(1, 9, 30))
        .bind(at(1, 9, 45))
        .execute(&mut *tx)
        .await;
        assert!(format!("{sneak:?}").contains("fs_resource_no_overlap"), "{sneak:?}");
    });
}

#[test]
fn a_cancelled_visit_frees_its_resources() {
    run(async {
        let shop = Shop::open("rs5").await;
        let van = resource(&shop, "Van 1").await.to_string();
        let first = shop.job(json!({})).await;
        let r = shop.act(&shop.dispatcher, "ServiceWorkOrder", first, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van))).await;
        shop.act(&shop.dispatcher, "ServiceAppointment", uid(&r["id"]), "cancel_appointment", json!({})).await;
        let second = shop.job(json!({})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", second, "schedule", plan(shop.bob, at(1, 9, 0), Some(&van))).await;
    });
}

#[test]
fn a_completed_job_frees_them() {
    run(async {
        let shop = Shop::open("rs6").await;
        let van = resource(&shop, "Van 1").await.to_string();
        let first = shop.job(json!({})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", first, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van))).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", first, "dispatch", json!({})).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", first, "arrive", json!({})).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", first, "complete", json!({})).await;
        let second = shop.job(json!({})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", second, "schedule", plan(shop.bob, at(1, 9, 0), Some(&van))).await;
    });
}

#[test]
fn moving_a_visit_keeps_or_replaces_resources() {
    run(async {
        let shop = Shop::open("rs7").await;
        let (van, kit) = (resource(&shop, "Van 1").await, resource(&shop, "Test kit").await);
        let wo = shop.job(json!({})).await;
        let r = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van.to_string()))).await;
        let appt = uid(&r["id"]);
        let row_id = rows(&shop, appt).await[0]["id"].clone();
        let kept = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 11, 0), None)).await;
        assert_eq!(uid(&kept["id"]), appt, "the same visit, moved");
        let now = rows(&shop, appt).await;
        assert_eq!((now.len(), now[0]["id"].clone(), now[0]["resource"].clone()), (1, row_id.clone(), json!(van.to_string())), "kept");
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 11, 0), Some(&format!("{van}, {kit}")))).await;
        let both = rows(&shop, appt).await;
        assert_eq!(both.len(), 2);
        assert_eq!(both.iter().find(|r| r["resource"] == json!(van.to_string())).unwrap()["id"], row_id, "the row that stays keeps its id");
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 11, 0), Some(""))).await;
        assert!(rows(&shop, appt).await.is_empty(), "an empty list takes them all off");
    });
}

#[test]
fn an_inactive_or_doubled_resource_is_refused() {
    run(async {
        let shop = Shop::open("rs8").await;
        let van = resource(&shop, "Van 1").await;
        let wo = shop.job(json!({})).await;
        let twice = shop.try_act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 9, 0), Some(&format!("{van},{van}")))).await;
        refused(twice, "invalid", "is listed twice");
        shop.update(&shop.manager, "ServiceResource", van, json!({"active": false})).await;
        let gone = shop.try_act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van.to_string()))).await;
        refused(gone, "invalid", "is inactive");
    });
}

#[test]
fn the_board_lists_resources() {
    run(async {
        let shop = Shop::open("rs9").await;
        let van = resource(&shop, "Van 1").await;
        resource(&shop, "Ladder").await;
        let wo = shop.job(json!({})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", plan(shop.alice, at(1, 9, 0), Some(&van.to_string()))).await;
        let day = today() + Duration::days(1);
        let req = ferrum_kernel::SiteRequest {
            tenant: shop.ws.tenant,
            user: Some(shop.dispatcher.clone()),
            method: "GET".into(),
            path: "/dispatch".into(),
            query: json!({"from": day.to_string(), "to": day.to_string()}).as_object().cloned().unwrap(),
            headers: Default::default(),
            body: vec![],
            client_ip: "203.0.113.9".into(),
        };
        let r = shop.k.hooks.site("field_service").unwrap().clone().handle(&shop.k, req).await.expect("the board");
        let board: Value = serde_json::from_slice(&r.body).unwrap();
        let names: Vec<Value> = board["resources"].as_array().unwrap().iter().map(|r| r["name"].clone()).collect();
        assert_eq!(names, [json!("Ladder"), json!("Van 1")]);
        let lane = board["technicians"].as_array().unwrap().iter().find(|t| t["technician"] == json!(shop.alice.to_string())).unwrap().clone();
        assert_eq!(lane["appointments"][0]["resources"], json!([{"id": van.to_string(), "name": "Van 1"}]));
    });
}

#[test]
fn a_technician_cannot_keep_resources() {
    run(async {
        let shop = Shop::open("rs10").await;
        refused(shop.try_insert(&shop.alice_u, "ServiceResource", json!({"resource_name": "Mine", "kind": "Tool"})).await, "forbidden", "");
    });
}
