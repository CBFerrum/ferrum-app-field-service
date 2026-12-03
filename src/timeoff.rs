//! Technicians' time off: a stretch a technician cannot be booked (leave, sickness, training, their
//! vehicle in for service). A block is not put over an active visit, and a visit is not booked into a
//! block (`appointment::check_free`): both take the technician's lock first and then read the other's
//! table, so whichever is written second sees the first.

use crate::appointment::{lock_technician, window};
use crate::logic::Ts;
use crate::{child_table, stored, ts};
use async_trait::async_trait;
use chrono::Duration;
use ferrum_domain::util::{id, s};
use ferrum_kernel::{Doc, DocHook, Error, HookCtx, Result};

/// A block is at most this long.
const MAX_DAYS: i64 = 366;

pub struct TimeOffHook;

#[async_trait]
impl DocHook for TimeOffHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let (Some(tech), Some(from), Some(to)) = (id(doc, "technician"), ts(doc, "from_time"), ts(doc, "to_time")) else { return Ok(()) };
        if to - from > Duration::days(MAX_DAYS) {
            return Err(Error::field("to_time", format!("a block of time off lasts at most {MAX_DAYS} days")));
        }
        let old = stored(hc, doc).await?;
        if old.as_ref().is_some_and(|o| id(o, "technician") == Some(tech) && ts(o, "from_time") == Some(from) && ts(o, "to_time") == Some(to)) {
            return Ok(());
        }
        lock_technician(hc.tx, hc.ctx.tenant, tech).await?;
        let table = child_table(hc.ctx, "ServiceAppointment", "technicians")?;
        let clash: Option<(String, Ts, Ts)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select coalesce(a.number, a.id::text), t.slot_start, t.slot_end from {table} t \
             join e_service_appointment a on a.tenant_id = t.tenant_id and a.id = t.parent_id \
             where t.tenant_id = $1 and t.busy and t.technician = $2 and tstzrange(t.slot_start, t.slot_end, '[)') && tstzrange($3, $4, '[)') \
             order by t.slot_start limit 1"
        )))
        .bind(hc.ctx.tenant)
        .bind(tech)
        .bind(from)
        .bind(to)
        .fetch_optional(&mut **hc.tx)
        .await?;
        match clash {
            Some((number, a, z)) => {
                let who = s(doc, "technician_name").unwrap_or("The technician");
                Err(Error::field("from_time", format!("{who} is booked {} on {number}: move that visit first", window(hc.ctx, a, z))))
            }
            None => Ok(()),
        }
    }
}
