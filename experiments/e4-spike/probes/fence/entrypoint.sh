#!/bin/sh
# E4 fence probe container init: start durable controller daemon, stay alive so
# individual processes (daemon/Runner) can be killed/restarted independently,
# and so the whole container can be killed/started for the server-restart form.
set -e
mkdir -p /state
sh -c 'echo $$ > /state/daemon.pid; exec python3 /app/fence_app.py --role controller --db /state/fence.db --port 8443 >> /state/daemon.log 2>&1' &
exec sleep infinity
