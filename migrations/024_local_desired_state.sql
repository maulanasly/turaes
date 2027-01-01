-- `desired_state` now also says what is wanted of apps on this host, where
-- `status = 'stopped'` used to double as the instruction.
UPDATE applications SET desired_state = 'stopped'
 WHERE server_id = 'local' AND status = 'stopped';
