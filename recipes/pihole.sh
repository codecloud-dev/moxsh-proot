#!/bin/sh
# 配方：Pi-hole 一键 DNS 广告过滤 —— 容器内轻量 DNS 服务。
# 注意：DNS 用 53 端口需特权；容器内默认用 MOX_PIHOLE_PORT=5353 非特权端口，
#       宿主/客户端可把 DNS 指向转发后的端口。
. /tmp/mox-proot-lib.sh
mox-proot_info "配置 Pi-hole（DNS 广告过滤）…"

MOX_PIHOLE_PORT="${MOX_PIHOLE_PORT:-5353}"
pkginstall pihole

DATA_DIR="$HOME/.mox-proot/pihole"
mkdir -p "$DATA_DIR/etc-pihole" "$DATA_DIR/etc-dnsmasq.d"

cat > "$DATA_DIR/start" <<EOF
#!/bin/sh
export PIHOLE_INTERFACE=eth0
export IPV4_ADDRESS=127.0.0.1
export DNS_PORT=${MOX_PIHOLE_PORT}
export WEB_PORT=${MOX_PIHOLE_PORT}
export PIHOLE_DNS_1=1.1.1.1
export PIHOLE_DNS_2=8.8.8.8
exec pihole -d -p ${MOX_PIHOLE_PORT} || exec pihole status
EOF
chmod +x "$DATA_DIR/start"

mox-proot_ok "Pi-hole 已配置：端口=${MOX_PIHOLE_PORT} 数据=$DATA_DIR"
mox-proot_info "启动：sh $DATA_DIR/start"
mox-proot_info "提示：53 端口需特权，容器内用 ${MOX_PIHOLE_PORT} 并经宿主转发"
