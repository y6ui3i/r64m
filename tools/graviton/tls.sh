#!/bin/bash
# The TLS race (R042, R093, R198): three launches, the three sides one after another
# in each. client.py beside this file (in ~ there) is the client; images r64m-goal:{amd64,arm64}.
D=~/tls; mkdir -p $D && cd $D
printf '%s\n' 'from fastapi import FastAPI' 'from fastapi.responses import PlainTextResponse' 'app = FastAPI()' '@app.get("/", response_class=PlainTextResponse)' 'def hello():' '    return "Hello, world"' > app.py
printf '%s\n' 'worker_processes 1;' 'pid /tmp/nginx.pid;' 'error_log /tmp/error.log;' 'events { worker_connections 64; }' 'http { access_log off; server { listen 8443 ssl; ssl_certificate /g/goal.crt; ssl_certificate_key /g/goal.key;' 'location / { proxy_pass http://127.0.0.1:8000; } } }' > nginx.conf
[ -e goal.crt ] || openssl req -x509 -newkey rsa:2048 -nodes -keyout goal.key -out goal.crt -days 30 -subj /CN=localhost -addext subjectAltName=DNS:localhost 2>/dev/null
chmod 644 goal.key
SERVE='cd /g && { python3 -m uvicorn app:app --host 127.0.0.1 --port 8000 > /tmp/uv.log 2>&1 & } && nginx -c /g/nginx.conf && exec sleep 100000'
for launch in 1 2 3; do
  for side in r64m qemu native; do
    case $side in
      r64m) args=(--platform linux/amd64 -v ~/bin:/r:ro --entrypoint /r/r64m-r198 r64m-goal:amd64 /bin/sh -c "$SERVE");;
      qemu) args=(--platform linux/amd64 --entrypoint /bin/sh r64m-goal:amd64 -c "$SERVE");;
      native) args=(--platform linux/arm64 --entrypoint /bin/sh r64m-goal:arm64 -c "$SERVE");;
    esac
    echo -n "launch $launch: "
    python3 ~/client.py $side 18443 $D/goal.crt docker run -d --name tls-$side -p 127.0.0.1:18443:8443 -v $D:/g:ro "${args[@]}"
    docker rm -f tls-$side > /dev/null
  done
done
