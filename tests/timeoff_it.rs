//! A technician's time off (`FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own workspace): no
//! visit is booked into it, it is not put over a booked visit, whichever comes second, and dispatch says who is off.

mod common;
use chrono::Duration;
use common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// Alice off on `days` from `from` to `to` o'clock, as the dispatcher records it.
async fn off(shop: &Shop, days: i64, from: u32, to: u32) -> ferrum_kernel::Result<ferrum_kernel::Doc> {
    shop.try_insert(
        &shop.dispatcher,
        "TechnicianTimeOff",
        json!({"technician": shop.alice.to_string(), "reason": "Leave", "from_time": iso(at(days, from, 0)), "to_time": iso(at(days, to, 0))}),
    )
    .await
}

fn schedule(start: chrono::DateTime<chrono::Utc>, tech: Uuid) -> Value {
    json!({"technician": tech.to_string(), "start": iso(start), "duration_minutes": 60})
}

#[test]
fn a_visit_is_not_booked_into_time_off() {
    run(async {
        let shop = Shop::open("to1").await;
        off(&shop, 1, 10, 12).await.expect("off");
        let wo = shop.job(json!({})).await;
        refused(shop.try_act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", schedule(at(1, 11, 0), shop.alice)).await, "invalid", "is off (Leave)");
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", schedule(at(1, 9, 0), shop.alice)).await;
        let later = shop.job(json!({})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", later, "schedule", schedule(at(1, 12, 0), shop.alice)).await;
    });
}

#[test]
fn time_off_is_not_put_over_a_visit() {
    run(async {
        let shop = Shop::open("to2").await;
        let wo = shop.job(json!({})).await;
        let booked = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", schedule(at(1, 10, 0), shop.alice)).await;
        let number = shop.get("ServiceAppointment", uid(&booked["id"])).await["number"].as_str().unwrap().to_string();
        refused(off(&shop, 1, 8, 18).await, "invalid", &number);
        shop.act(&shop.dispatcher, "ServiceAppointment", uid(&booked["id"]), "cancel_appointment", json!({})).await;
        off(&shop, 1, 8, 18).await.expect("taken once the visit is cancelled");
    });
}

#[test]
fn moving_a_visit_into_time_off_is_refused() {
    run(async {
        let shop = Shop::open("to3").await;
        let wo = shop.job(json!({})).await;
        let booked = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", schedule(at(1, 8, 0), shop.alice)).await;
        off(&shop, 1, 10, 12).await.expect("off");
        let moved = shop
            .try_update(
                &shop.dispatcher,
                "ServiceAppointment",
                uid(&booked["id"]),
                json!({"scheduled_start": iso(at(1, 11, 0)), "scheduled_end": iso(at(1, 12, 0))}),
            )
            .await;
        refused(moved, "invalid", "is off");
    });
}

#[test]
fn a_block_and_a_booking_at_once_keep_one() {
    run(async {
        let shop = Arc::new(Shop::open("to4").await);
        for round in 0..20u32 {
            let hour = 6 + (round % 12);
            let day = 2 + (round / 12) as i64;
            let wo = shop.job(json!({})).await;
            let (a, b) = (shop.clone(), shop.clone());
            let gate = Arc::new(tokio::sync::Barrier::new(2));
            let (g1, g2) = (gate.clone(), gate.clone());
            let block = tokio::spawn(async move {
                g1.wait().await;
                a.try_insert(
                    &a.dispatcher,
                    "TechnicianTimeOff",
                    json!({"technician": a.alice.to_string(), "reason": "Sick", "from_time": iso(at(day, hour, 0)), "to_time": iso(at(day, hour + 1, 0))}),
                )
                .await
                .is_ok()
            });
            let book = tokio::spawn(async move {
                g2.wait().await;
                b.try_act(&b.dispatcher, "ServiceWorkOrder", wo, "schedule", schedule(at(day, hour, 0), b.alice)).await.is_ok()
            });
            let (blocked, booked) = (block.await.unwrap(), book.await.unwrap());
            assert!(blocked != booked, "round {round}: exactly one of them (block {blocked}, booking {booked})");
        }
    });
}

#[test]
fn the_ranking_says_who_is_off() {
    run(async {
        let shop = Shop::open("to5").await;
        off(&shop, 1, 8, 18).await.expect("off");
        let wo = shop.job(json!({})).await;
        let r = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "suggest_technicians", json!({"start": iso(at(1, 10, 0))})).await;
        let alice = r["technicians"].as_array().unwrap().iter().find(|t| t["technician"] == json!(shop.alice.to_string())).unwrap().clone();
        assert_eq!(alice["eligible"], json!(false));
        assert!(alice["reasons"].as_array().unwrap().iter().any(|x| x.as_str().unwrap().starts_with("off: Leave")), "{alice}");
    });
}

#[test]
fn the_board_carries_time_off() {
    run(async {
        let shop = Shop::open("to6").await;
        let block = uid(&shop
            .insert(
                &shop.dispatcher,
                "TechnicianTimeOff",
                json!({"technician": shop.alice.to_string(), "reason": "Training", "from_time": iso(at(0, 9, 0)), "to_time": iso(at(3, 17, 0))}),
            )
            .await);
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
        let lane = board["technicians"].as_array().unwrap().iter().find(|t| t["technician"] == json!(shop.alice.to_string())).unwrap().clone();
        assert_eq!(
            lane["time_off"],
            json!([{"id": block.to_string(), "reason": "Training", "start": iso(at(1, 0, 0)), "end": iso(at(2, 0, 0))}]),
            "clipped to the day asked"
        );
    });
}

#[test]
fn a_technician_sees_only_their_own_time_off() {
    run(async {
        let shop = Shop::open("to7").await;
        off(&shop, 1, 8, 18).await.expect("off");
        shop.insert(
            &shop.dispatcher,
            "TechnicianTimeOff",
            json!({"technician": shop.bob.to_string(), "reason": "Leave", "from_time": iso(at(1, 8, 0)), "to_time": iso(at(1, 18, 0))}),
        )
        .await;
        assert_eq!(shop.list(&shop.alice_u, "TechnicianTimeOff", json!({})).await.len(), 1);
        assert_eq!(shop.list(&shop.dispatcher, "TechnicianTimeOff", json!({})).await.len(), 2);
    });
}

#[test]
fn a_technician_cannot_add_time_off() {
    run(async {
        let shop = Shop::open("to8").await;
        let mine = shop
            .try_insert(
                &shop.alice_u,
                "TechnicianTimeOff",
                json!({"technician": shop.alice.to_string(), "reason": "Leave", "from_time": iso(at(1, 8, 0)), "to_time": iso(at(1, 18, 0))}),
            )
            .await;
        refused(mine, "forbidden", "");
    });
}

#[test]
fn a_block_ends_after_it_starts_and_is_at_most_a_year() {
    run(async {
        let shop = Shop::open("to9").await;
        refused(off(&shop, 1, 12, 10).await, "invalid", "to_time");
        let long = shop
            .try_insert(
                &shop.dispatcher,
                "TechnicianTimeOff",
                json!({"technician": shop.alice.to_string(), "reason": "Leave", "from_time": iso(at(1, 8, 0)), "to_time": iso(at(400, 8, 0))}),
            )
            .await;
        refused(long, "invalid", "to_time");
    });
}
