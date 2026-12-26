# bmux_diagnostic_log

Segmented diagnostic log writer used by bmux runtime processes, and a
size-limited log that several processes append to. Old logs are
pruned at the start, after each rotation and at an interval, by age and by total
size. A run directory is locked while its process lives, so no other process
deletes it.
