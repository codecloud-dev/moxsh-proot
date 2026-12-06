#!/bin/sh
# 配方：Nginx 一键 Web 服务 —— 静态站点 / 反向代理，容器内非特权端口。
# 端口可覆盖：MOX_NGINX_PORT（默认 8080，避开 80 无需 root）。
. /tmp/mox-proot-lib.sh
mox-proot_info "配置 Nginx（Web 服务）…"

MOX_NGINX_PORT="${MOX_NGINX_PORT:-8080}"
pkginstall nginx

# 容器内配置目录（非系统级，避免与宿主/其它容器冲突）。
CONF_DIR="$HOME/.mox-proot/nginx"
mkdir -p "$CONF_DIR/conf.d" "$CONF_DIR/html" "$CONF_DIR/logs"

if [ ! -f "$CONF_DIR/conf.d/default.conf" ]; then
    cat > "$CONF_DIR/conf.d/default.conf" <<EOF
server {
    listen ${MOX_NGINX_PORT};
    root  \$HOME/.mox-proot/nginx/html;
    index index.html;
    location / { try_files \$uri \$uri/ =404; }
}
EOF
fi
[ -f "$CONF_DIR/html/index.html" ] || printf '<h1>mox-proot nginx</h1>\n' > "$CONF_DIR/html/index.html"

cat > "$CONF_DIR/start" <<EOF
#!/bin/sh
exec nginx -g 'daemon off;' -c "$CONF_DIR/conf.d/default.conf" \\
    -p "$CONF_DIR" -e "$CONF_DIR/logs/error.log"
EOF
chmod +x "$CONF_DIR/start"

mox-proot_ok "Nginx 已配置：端口=${MOX_NGINX_PORT} 站点根=$CONF_DIR/html"
mox-proot_info "启动：sh $CONF_DIR/start"
mox-proot_info "改端口：MOX_NGINX_PORT=9090 sh $CONF_DIR/start"
