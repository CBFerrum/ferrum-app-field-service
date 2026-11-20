-- Technicians' time off: bookings and blocks of one technician are looked up by time.
create index if not exists fs_time_off_by_technician on e_technician_time_off (tenant_id, technician, from_time, to_time);
