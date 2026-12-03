-- Technicians' time off: bookings and blocks of one technician are looked up by time.
create index if not exists fs_time_off_by_technician on e_technician_time_off (
  -- window: safe, the table is new with this release (Field Service 0.4.0 is the first with time off): the schema sync makes it
  -- and runs this file in one start, before any request, so the build holds no writes and no row waits.
  tenant_id, technician, from_time, to_time);
