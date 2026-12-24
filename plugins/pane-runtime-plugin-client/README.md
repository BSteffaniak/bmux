# bmux_pane_runtime_plugin_client

What a program needs to call the pane runtime plugin over a bmux connection:
attach grants and opens, viewports, layouts, snapshots, output and input, as
methods on `bmux_client`'s clients. bmux's own attach and the playbook engine
use it.
