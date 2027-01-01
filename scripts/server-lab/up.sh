#!/bin/bash
# Servers in docker for the ignored Rust tests of the server functions.
#   up.sh server   tt-lab-server, bare: SSH on 127.0.0.1:2243, users root and op (sudo), password labpass
#                  run-rust-lib-tests.ps1 --ignored --nocapture lab_install_update_and_back
#                  run-rust-lib-tests.ps1 --ignored --nocapture lab_panel      (needs the server the first one leaves)
#                  TT_LAB_DOMAIN=trusttunnel.local, or main.example.org for a signed certificate and a site
#                  run-rust-lib-tests.ps1 --ignored --nocapture lab_wizard_on_a_bare_server
#                  run-rust-lib-tests.ps1 --ignored --nocapture lab_telegram_proxy    (main.example.org only)
#   up.sh relay    tt-lab-main with a running endpoint, and tt-lab-relay, bare
#                  TT_RELAY_LAB_MAIN=tt-lab-main TT_RELAY_LAB_RELAY=tt-lab-relay
#                  run-rust-lib-tests.ps1 --ignored --nocapture lab_setup_repair_failures_and_removal
#   up.sh down     removes them
# A second word names the system: up.sh server ubuntu:24.04
set -e
export MSYS_NO_PATHCONV=1
cd "$(dirname "$0")"
start() {
  local name=$1; shift
  docker run -d --name "$name" --privileged --cgroupns=private --tmpfs /run --tmpfs /run/lock "$@" tt-lab >/dev/null
}
image() {
  docker build -q -t tt-lab --build-arg "BASE=${1:-debian:12-slim}" .
}
case $1 in
down)
  docker rm -f tt-lab-server tt-lab-main tt-lab-relay 2>/dev/null || true
  docker network rm tt-lab 2>/dev/null || true
  exit ;;
server)
  image "$2"
  start tt-lab-server --hostname main -p 127.0.0.1:2243:22 --add-host main.test:127.0.0.1 \
    --add-host main.example.org:127.0.0.1 --add-host trusttunnel.local:127.0.0.1
  sleep 2
  # Without the second unit only root may sign in, after a reboot as well.
  docker exec tt-lab-server systemctl enable --now ssh systemd-user-sessions
  docker exec tt-lab-server systemctl add-wants multi-user.target systemd-user-sessions
  # The image has no unit switched on. With the package of a real system the firewall starts by itself.
  docker exec tt-lab-server systemctl enable ufw
  # The authority that the stand-in for certbot signs with. The stand-in goes before the package that
  # the wizard installs.
  docker exec -i tt-lab-server bash -s <<'X'
set -e
cp /usr/bin/certbot /usr/local/bin/certbot
mkdir -p /lab && cd /lab
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout ca.key -out ca.pem -days 3650 -subj '/CN=Lab CA' -addext 'basicConstraints=critical,CA:TRUE' 2>/dev/null
cp ca.pem /usr/local/share/ca-certificates/lab.crt && update-ca-certificates >/dev/null 2>&1
X
  ;;
relay)
  image "$2"
  docker network create --subnet 172.43.0.0/24 --ipv6 --subnet fd43:43::/64 tt-lab >/dev/null # pii-gate-allow: a network inside docker
  hosts=(--add-host main.test:172.43.0.10 --add-host relay.test:172.43.0.20) # pii-gate-allow: a network inside docker
  start tt-lab-main --hostname main --network tt-lab --ip 172.43.0.10 --ip6 fd43:43::10 "${hosts[@]}" # pii-gate-allow: a network inside docker
  start tt-lab-relay --hostname relay --network tt-lab --ip 172.43.0.20 --ip6 fd43:43::20 "${hosts[@]}" # pii-gate-allow: a network inside docker
  sleep 3
  node ../../gui-pro/src-tauri/endpoint-mod/pack.cjs -d ../../gui-pro/src-tauri/endpoint-mod/trusttunnel_endpoint-x86_64.br |
    docker exec -i tt-lab-main sh -c 'mkdir -p /opt/trusttunnel && cat > /opt/trusttunnel/trusttunnel_endpoint && chmod 755 /opt/trusttunnel/trusttunnel_endpoint'
  docker exec -i tt-lab-main bash -s <<'X'
set -e
L=/etc/letsencrypt/live/main.test
mkdir -p /lab $L && cd /lab
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout ca.key -out ca.pem -days 3650 -subj '/CN=Lab CA' -addext 'basicConstraints=critical,CA:TRUE' 2>/dev/null
cp ca.pem /usr/local/share/ca-certificates/lab.crt && update-ca-certificates >/dev/null 2>&1
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout $L/privkey.pem -out m.csr -subj '/CN=main.test' 2>/dev/null
printf 'subjectAltName=DNS:main.test\n' > m.ext
openssl x509 -req -in m.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 90 -extfile m.ext -out m.pem 2>/dev/null
cat m.pem ca.pem > $L/fullchain.pem
cd /opt/trusttunnel
cat > vpn.toml <<'T'
listen_address = "[::]:443"
credentials_file = "credentials.toml"
rules_file = "rules.toml"
ipv6_available = true
allow_private_network_connections = false
tls_handshake_timeout_secs = 10
client_listener_timeout_secs = 600
connection_establishment_timeout_secs = 30
tcp_connections_timeout_secs = 604800
udp_connections_timeout_secs = 300

[listen_protocols.http1]
upload_buffer_size = 32768

[listen_protocols.http2]

[listen_protocols.quic]

[forward_protocol]
direct = {}
T
printf '[[client]]\nusername = "lab"\npassword = "labpass"\n' > credentials.toml
: > rules.toml
printf '[[main_hosts]]\nhostname = "main.test"\ncert_chain_path = "%s/fullchain.pem"\nprivate_key_path = "%s/privkey.pem"\n' $L $L > hosts.toml
cat > /etc/systemd/system/trusttunnel.service <<'U'
[Unit]
Description=TrustTunnel endpoint
After=network.target
[Service]
Type=simple
WorkingDirectory=/opt/trusttunnel
ExecStart=/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml
Restart=on-failure
RestartSec=5
[Install]
WantedBy=multi-user.target
U
systemctl daemon-reload; systemctl enable --now trusttunnel 2>/dev/null; sleep 2; systemctl is-active trusttunnel
X
  ;;
*) sed -n '2,14s/^# \{0,1\}//p' up.sh; exit 1 ;;
esac
