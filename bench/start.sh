#!/bin/sh
# start.sh: same two processes as the Cellfile procs.
/usr/bin/node /app/app.js &
exec /usr/sbin/nginx -g 'daemon off;'
