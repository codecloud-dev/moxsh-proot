#!/bin/sh
# 配方：Gitea 一键 Git 服务 —— 轻量自托管代码仓库。
# 端口可覆盖：MOX_GITEA_PORT（默认 3000）。数据落在容器 HOME，随备份走。
. /tmp/mox-proot-lib.sh
mox-proot_info "配置 Gitea（自托管 Git 服务）…"

MOX_GITEA_PORT="${MOX_GITEA_PORT:-3000}"
pkginstall gitea

DATA_DIR="$HOME/.mox-proot/gitea"
mkdir -p "$DATA_DIR/data" "$DATA_DIR/log" "$DATA_DIR/custom/conf"

# 首次生成最小配置（SQLite，零外部依赖）；已存在则不覆盖。
if [ ! -f "$DATA_DIR/custom/conf/app.ini" ]; then
    cat > "$DATA_DIR/custom/conf/app.ini" <<EOF
[server]
HTTP_PORT = ${MOX_GITEA_PORT}
ROOT_URL  = http://127.0.0.1:${MOX_GITEA_PORT}/
DOMAIN    = 127.0.0.1

[database]
DB_TYPE = sqlite3
PATH    = $DATA_DIR/data/gitea.db

[repository]
ROOT = $DATA_DIR/data/gitea-repositories

[log]
ROOT_PATH = $DATA_DIR/log
EOF
fi

cat > "$DATA_DIR/start" <<EOF
#!/bin/sh
exec gitea web -c "$DATA_DIR/custom/conf/app.ini"
EOF
chmod +x "$DATA_DIR/start"

mox-proot_ok "Gitea 已配置：端口=${MOX_GITEA_PORT} 数据=$DATA_DIR"
mox-proot_info "启动：sh $DATA_DIR/start"
mox-proot_info "首次访问 http://127.0.0.1:${MOX_GITEA_PORT}/ 完成管理员初始化"
