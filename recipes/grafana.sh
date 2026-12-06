#!/bin/sh
# 配方：Grafana 一键监控面板 —— 指标可视化。
# 端口可覆盖：MOX_GRAFANA_PORT（默认 3001，避开 Gitea 的 3000）。
. /tmp/mox-proot-lib.sh
mox-proot_info "配置 Grafana（监控面板）…"

MOX_GRAFANA_PORT="${MOX_GRAFANA_PORT:-3001}"
pkginstall grafana

DATA_DIR="$HOME/.mox-proot/grafana"
mkdir -p "$DATA_DIR/data" "$DATA_DIR/logs" "$DATA_DIR/plugins"

cat > "$DATA_DIR/start" <<EOF
#!/bin/sh
export GF_SERVER_HTTP_PORT=${MOX_GRAFANA_PORT}
export GF_SERVER_HTTP_ADDR=127.0.0.1
export GF_PATHS_DATA="$DATA_DIR/data"
export GF_PATHS_LOGS="$DATA_DIR/logs"
export GF_PATHS_PLUGINS="$DATA_DIR/plugins"
export GF_SECURITY_ADMIN_PASSWORD="\${MOX_GRAFANA_ADMIN:-admin}"
exec grafana-server --homepath=/usr/share/grafana
EOF
chmod +x "$DATA_DIR/start"

mox-proot_ok "Grafana 已配置：端口=${MOX_GRAFANA_PORT} 数据=$DATA_DIR"
mox-proot_info "启动：sh $DATA_DIR/start"
mox-proot_info "默认账号 admin / 密码由 MOX_GRAFANA_ADMIN 覆盖（建议改）"
