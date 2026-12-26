#!/bin/sh
# cars 车机 <-> U 盘 配置备份与恢复。
# 依据《车机程序 U 盘备份与恢复规范》实现（OpenList 车机版模型）。
#
#   usb-sync.sh restore   启动时执行：U 盘 -> 车机（在后台服务停止后、启动前调用）
#   usb-sync.sh watch     后台循环：车机 -> U 盘（配置变化时备份）
#   usb-sync.sh backup     立即备份一次（调试用）
#   usb-sync.sh readme    刷新 U 盘 README.txt
#
# 原则：程序只在车机运行，U 盘只放备份；U 盘可选，读写失败就跳过不报错；
# 车机上有未备份改动时以车机为准，不被旧备份覆盖。
set -u
APP=carplay

# 车机侧（运行位置，持久分区）
DATA="${CARPLAY_DATA_DIR:-/var/car-menu/carplay-d/data}"

# U 盘侧（备份位置）。可用 --home 或 CARPLAY_USB_HOME 覆盖；旧固件挂 /media 下。
USB=""
pick_usb_home() {
    if [ -n "${CARPLAY_USB_HOME:-}" ]; then USB="$CARPLAY_USB_HOME"; return; fi
    for base in /mnt/usb /media/*/ /media/usb* /mnt/*/; do
        [ -d "$base" ] || continue
        case "$base" in */) USB="${base}.app/$APP" ;; *) USB="$base/.app/$APP" ;; esac
        return
    done
    USB="/mnt/usb/.app/$APP"
}

# 要同步的配置/身份（全是 JSON/文件，程序本身原子写；无 SQLite）。
# 不含日志、缓存、临时文件与 backup.* 标记。
SYNC_ITEMS="prefs.json airplay_identity.json lockdown_host_ids.json settings.env pairings lockdown offline-mfi"

STAMP_C="$DATA/backup.stamp"
DIRTY_C="$DATA/backup.dirty"
STAMP_U_rel="data/backup.stamp"

log() { echo "[usb-sync] $*"; }

# ---- 第 6 节：U 盘是否真的可写（每次都判，不缓存）----
usb_writable() {
    mkdir -p "$USB/data" 2>/dev/null || return 1
    ( : > "$USB/.write-test" ) 2>/dev/null || return 1
    rm -f "$USB/.write-test" 2>/dev/null || true
    return 0
}

usb_has_backup() {
    [ -d "$USB/data" ] || return 1
    for it in $SYNC_ITEMS; do
        [ -e "$USB/data/$it" ] && return 0
    done
    return 1
}

car_has_config() {
    for it in $SYNC_ITEMS; do
        [ -e "$DATA/$it" ] && return 0
    done
    return 1
}

read_stamp() { # $1=file
    [ -f "$1" ] && head -n1 "$1" 2>/dev/null | tr -cd '0-9' || true
}

# 配置签名：每个文件/目录内文件的 路径+mtime+大小
config_sig() {
    for it in $SYNC_ITEMS; do
        p="$DATA/$it"
        [ -e "$p" ] || continue
        if [ -d "$p" ]; then
            find "$p" -type f ! -name '.*' -exec stat -c '%n %Y %s' {} \; 2>/dev/null
        else
            stat -c '%n %Y %s' "$p" 2>/dev/null
        fi
    done | sort | tr '\n' ';'
}

# ---- 第 5.3 节：执行一次备份（临时文件 + 改名；两份 stamp 最后写，先写 U 盘）----
do_backup() {
    usb_writable || return 1
    mkdir -p "$USB/data" 2>/dev/null || return 1
    for it in $SYNC_ITEMS; do
        src="$DATA/$it"
        [ -e "$src" ] || continue
        if [ -d "$src" ]; then
            tmp="$USB/data/.$it.tmp.$$"
            rm -rf "$tmp" 2>/dev/null || true
            cp -R "$src" "$tmp" 2>/dev/null || { rm -rf "$tmp" 2>/dev/null; return 1; }
            # 去掉拷进来的在途临时文件（配对保存时的 .{hex}.{uuid}），不动 tmp 顶层本身
            find "$tmp" -mindepth 1 -name '.*' -type f -delete 2>/dev/null || true
            rm -rf "$USB/data/$it" 2>/dev/null || true
            mv -f "$tmp" "$USB/data/$it" 2>/dev/null || { rm -rf "$tmp" 2>/dev/null; return 1; }
        else
            tmp="$USB/data/.$it.tmp.$$"
            cp -R "$src" "$tmp" 2>/dev/null || { rm -f "$tmp" 2>/dev/null; return 1; }
            mv -f "$tmp" "$USB/data/$it" 2>/dev/null || { rm -f "$tmp" 2>/dev/null; return 1; }
        fi
    done
    chmod -R a+rX "$USB/data" 2>/dev/null || true   # exFAT 可能失败，忽略
    stamp="$(date +%s)"
    printf '%s\n' "$stamp" > "$USB/$STAMP_U_rel" 2>/dev/null || return 1   # 先写 U 盘那份
    printf '%s\n' "$stamp" > "$STAMP_C" 2>/dev/null || true
    rm -f "$DIRTY_C" 2>/dev/null || true
    log "已备份到 U 盘 ($USB/data) stamp=$stamp"
    return 0
}

# ---- 第 4 节：恢复 U 盘 -> 车机 ----
do_restore() {
    for it in $SYNC_ITEMS; do
        src="$USB/data/$it"
        [ -e "$src" ] || continue
        rm -rf "$DATA/$it" 2>/dev/null || true
        cp -R "$src" "$DATA/$it" 2>/dev/null || { log "恢复 $it 失败，跳过"; continue; }
    done
    chmod -R u+rwX "$DATA" 2>/dev/null || true
    us="$(read_stamp "$USB/$STAMP_U_rel")"
    [ -z "$us" ] && us="$(date +%s)"   # 旧备份没 stamp，用当前时间
    printf '%s\n' "$us" > "$STAMP_C" 2>/dev/null || true
    rm -f "$DIRTY_C" 2>/dev/null || true
    log "已从 U 盘恢复配置 stamp=$us"
}

cmd_restore() {
    pick_usb_home
    if ! usb_writable; then log "U 盘不可用，跳过恢复"; return 0; fi
    if ! usb_has_backup; then log "U 盘上没有备份，跳过"; return 0; fi
    if ! car_has_config; then log "车机无配置 -> 恢复"; do_restore; return 0; fi
    if [ -f "$DIRTY_C" ]; then log "车机有未备份改动(backup.dirty) -> 保留车机的"; return 0; fi
    cs="$(read_stamp "$STAMP_C")"; us="$(read_stamp "$USB/$STAMP_U_rel")"
    if [ -n "$cs" ] && [ "$cs" = "$us" ]; then log "两边一致 -> 不动"; return 0; fi
    log "stamp 不一致(车机=$cs U盘=$us) -> 恢复"; do_restore
}

# ---- 第 5 节：后台循环 车机 -> U 盘 ----
cmd_watch() {
    pick_usb_home
    # 单实例
    lock="$DATA/.usb-sync.lock"
    exec 8>"$lock" 2>/dev/null || true
    if command -v flock >/dev/null 2>&1; then flock -n 8 || { log "watch 已在运行"; exit 0; }; fi
    log "watch 启动 DATA=$DATA USB=$USB"
    last_sig=""; last_backup_sig=""; last_backup_t=0
    while true; do
        sleep 5
        sig="$(config_sig)"
        [ "$sig" = "$last_backup_sig" ] && { last_sig="$sig"; continue; }   # 和上次备份一样，不做
        touch "$DIRTY_C" 2>/dev/null || true                               # 有改动未备份
        if [ "$sig" != "$last_sig" ]; then last_sig="$sig"; continue; fi   # 还在变，等稳定
        now="$(date +%s)"
        [ $((now - last_backup_t)) -lt 20 ] && continue                    # 限频 20s
        pick_usb_home
        if do_backup; then last_backup_sig="$sig"; last_backup_t="$now"; fi
    done
}

cmd_backup() { pick_usb_home; do_backup || log "备份失败(稍后重试)"; }

write_readme() {
    pick_usb_home
    usb_writable || return 0
    cat > "$USB/README.txt" 2>/dev/null <<EOF || true
cars (无线 CarPlay) U 盘备份目录
================================
本目录是车机程序的备份，程序本身在车机上运行，拔掉 U 盘不影响使用。

pkg/        安装包（当前版本）
install.sh  安装/恢复脚本（离线）
data/       配置与配对身份备份（prefs.json / airplay_identity.json / pairings 等）
            backup.stamp = 最近一次备份时间

重启或重装后，断网恢复：
  bash $USB/install.sh

仅卸载程序（保留配置与备份）：install.sh --purge 才会一并删除。
EOF
}

# 支持 "usb-sync.sh --home DIR CMD"
if [ "${1:-}" = "--home" ]; then CARPLAY_USB_HOME="${2:-}"; export CARPLAY_USB_HOME; shift 2 2>/dev/null || shift $#; fi

case "${1:-watch}" in
    restore) cmd_restore ;;
    watch)   cmd_watch ;;
    backup)  cmd_backup ;;
    readme)  write_readme ;;
    *) echo "用法: usb-sync.sh [--home DIR] {restore|watch|backup|readme}"; exit 2 ;;
esac
