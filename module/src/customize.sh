#!/system/bin/sh
# ============================================================
#  customize.sh —— 安装时执行
#
#  KernelSU/APatch 内置安装器会 source 本文件。
#  可用变量: MODPATH TMPDIR ZIPFILE ARCH IS64BIT API KSU APATCH
#  可用函数: ui_print abort set_perm set_perm_recursive
# ============================================================
# shellcheck disable=SC2034

# 自行解包（需要按架构挑选文件，不能依赖默认解包）
SKIPUNZIP=1

MODNAME="澎湃充控 HyperPower"

ui_print " "
ui_print "  ╔══════════════════════════════════════╗"
ui_print "  ║   $MODNAME"
ui_print "  ║   按电池温度闭环控制充电速度"
ui_print "  ╚══════════════════════════════════════╝"
ui_print " "

# ---------- 1. 环境门禁 ----------
# 支持基线：Android 12（API 31）及以上；与 module.yaml 的 androidMinApi 保持一致。
# 先验证纯十进制整数，避免 [ "$API" -lt 31 ] 在空值/非数字输入上报错后继续安装。
_api_supported() {
  case "$1" in
    ''|*[!0-9]*|0[0-9]*|*[0-9][0-9][0-9][0-9]*) return 2 ;;
  esac
  [ "$1" -ge 31 ] 2>/dev/null
}

if _api_supported "$API"; then
  :
else
  _api_status=$?
  if [ "$_api_status" -eq 2 ]; then
    abort "! API 必须是十进制整数，当前值: ${API:-空}"
  else
    abort "! 需要 Android 12 (API 31) 及以上，当前 API: ${API:-未知}"
  fi
fi

# 仅支持 arm64
case "$ARCH" in
  arm64) ;;
  *) abort "! 不支持的架构: $ARCH（本模块仅支持 arm64-v8a）" ;;
esac

if [ -z "$KSU" ] && [ -z "$APATCH" ]; then
  ui_print "- 未检测到 KernelSU/APatch 环境，将以兼容模式继续"
fi

# ---------- 2. 解包 ----------
ui_print "- 解包模块文件"

_ver=$(grep '^version=' "$TMPDIR/module.prop" 2>/dev/null | cut -d= -f2)
ui_print "- 模块版本：v${_ver:-unknown}"

# 解出全部内容
#
# 🔴 曾经写成 `unzip ... -x 'META-INF/*' 'checksum.sha256'` —— 把校验清单
#    也排除掉了。而下面第 3 步又要检查 `$MODPATH/checksum.sha256` 是否存在，
#    于是**校验永远被跳过**（真机安装日志里从来没有"校验文件完整性"那一行）。
#
# 现在让清单一起解出来，校验完再删。校验清单本身不在清单里
# （不能自我校验），因此排除它不影响完整性验证。
unzip -o "$ZIPFILE" -x 'META-INF/*' -d "$MODPATH" >&2
[ $? -ne 0 ] && abort "! 解包失败"

# ---------- 2.5 停止旧进程（升级 / 覆盖安装）----------
#
# 🔴 为什么必须在这里杀：2026-11-01 二进制改名为 `bin/hyperpower`，
#    而**旧版本**跑的是 `bin/thermo`。KernelSU 更新模块**不会**停止旧进程 ——
#    它们持有已被删除的可执行文件 inode 继续运行，于是新旧两个 worker
#    同时写 sysfs，直接违反 R1（唯一写者）。真机表现：限制值随机跳变、
#    刚设的上限被另一个进程改回去。
#
# ⚠️ 必须按**可执行路径**匹配：模块目录 `/data/adb/modules/a_hyperpower`
#    本身就含 "hyperpower"，裸 `pkill -f hyperpower` 会误杀访问模块目录的进程。
ui_print "- 停止正在运行的旧进程"
for _pat in "/bin/thermo supervisor" "/bin/thermo worker" \
            "/bin/hyperpower supervisor" "/bin/hyperpower worker"; do
  pkill -f "$_pat" 2>/dev/null || true
done
sleep 1
for _pat in "/bin/thermo supervisor" "/bin/thermo worker" \
            "/bin/hyperpower supervisor" "/bin/hyperpower worker"; do
  pkill -9 -f "$_pat" 2>/dev/null || true
done
sleep 1

# 再确认一次：仍有旧进程说明它杀不掉（常见于 D 状态）。
# 此时继续安装会导致新旧两个 worker 同时写 sysfs，必须让用户先重启。
#
# ⚠️ 不能只靠 `pgrep -f "<子串>"` 下结论：任何 cmdline 里恰好含
#    `/bin/hyperpower worker` 的**无关**进程（用户自己跑的 grep/tail、
#    别的脚本）都会命中，然后 abort 掉一次本来正常的安装，
#    而提示词「仍有旧进程未退出」完全误导。
#    所以再加一道 `/proc/PID/exe` 校验：必须真的是 hyperpower / thermo 这个二进制。
_left=""
for _pat in "/bin/thermo supervisor" "/bin/thermo worker" \
            "/bin/hyperpower supervisor" "/bin/hyperpower worker"; do
  for _p in $(pgrep -f "$_pat" 2>/dev/null); do
    _exe=$(readlink "/proc/$_p/exe" 2>/dev/null) || continue
    # 二进制被替换/删除后，readlink 结果会带 " (deleted)" 后缀
    _exe=${_exe% (deleted)}
    case "$_exe" in
      */bin/hyperpower|*/bin/thermo) _left="$_left $_p" ;;
    esac
  done
done
if [ -n "$(echo $_left | tr -d ' ')" ]; then
  abort "! 仍有旧进程未退出（PID:$(echo $_left)）。请先重启手机，再重新安装模块。"
fi

# ---------- 3. 完整性校验 ----------
# 只校验分发的文件（`checksum.sha256` 自己不在清单内）
if [ -f "$MODPATH/checksum.sha256" ] && [ -f "$MODPATH/verify.sh" ]; then
  ui_print "- 校验文件完整性"
  # shellcheck disable=SC1091
  . "$MODPATH/verify.sh"
  if ! verify_module "$MODPATH"; then
    abort "! 文件校验失败 —— 安装包可能已损坏，请重新下载"
  fi
  # 校验脚本不保留在模块目录
  rm -f "$MODPATH/checksum.sha256" "$MODPATH/verify.sh"
else
  # ⚠️ 静默跳过是危险的：用户会以为"安装成功"= 文件完好
  ui_print "! 未找到校验清单，跳过完整性校验（安装包可能不完整）"
fi

# ---------- 4. 权限 ----------
# ⚠️ webroot/ 的权限与 SELinux context 由管理器自动设置，此处绝不触碰
ui_print "- 设置文件权限"

set_perm "$MODPATH/bin/hyperpower" 0 0 0755
set_perm "$MODPATH/bin/ctl"    0 0 0755
set_perm "$MODPATH/bin/daemon" 0 0 0755
set_perm "$MODPATH/module.prop" 0 0 0644

[ -f "$MODPATH/module.yaml" ] && set_perm "$MODPATH/module.yaml" 0 0 0644
[ -f "$MODPATH/service.sh" ]     && set_perm "$MODPATH/service.sh"     0 0 0755
[ -f "$MODPATH/uninstall.sh" ]   && set_perm "$MODPATH/uninstall.sh"   0 0 0755
[ -f "$MODPATH/post-fs-data.sh" ] && set_perm "$MODPATH/post-fs-data.sh" 0 0 0755
# ⚠️ 本模块**不使用** `action.sh`
#
# 管理器里的 Action 快捷方式（模块卡片左侧那个运行图标）由 `action.sh` 驱动；
# 本模块不提供该脚本 ⇒ **管理器不会显示左侧按钮**，只保留右侧的 WebUI 入口。
#
# 之所以移除：状态查看已由 WebUI 承担，多一个只读摘要按钮价值不大。
# 若日后需要，重新加入 `action.sh` 即可自动恢复该按钮（无需改此处）。

if [ -d "$MODPATH/profiles" ]; then
  set_perm_recursive "$MODPATH/profiles" 0 0 0644 0644
fi
if [ -d "$MODPATH/defaults" ]; then
  set_perm_recursive "$MODPATH/defaults" 0 0 0644 0644
fi

# ---------- 5. 数据目录 ----------
# 配置与模块目录分离：升级/重装模块不丢配置
DATADIR=/data/adb/hyperpower
ui_print "- 初始化数据目录"

mkdir -p "$DATADIR/logs" "$DATADIR/ipc" 2>/dev/null
chmod 700 "$DATADIR" 2>/dev/null
chown 0:0 "$DATADIR" 2>/dev/null

if [ -f "$DATADIR/config.json" ]; then
  ui_print "  检测到已有配置，保留（升级不覆盖）"
else
  ui_print "  首次安装，写入默认配置"
  cp -f "$MODPATH/defaults/config.json" "$DATADIR/config.json" 2>/dev/null \
    || abort "! 写入默认配置失败，请检查 /data 剩余空间"
fi

# presets 与 config 分开检查：升级时 config 存在但 presets 可能缺失/损坏
if [ ! -f "$DATADIR/presets.json" ]; then
  ui_print "  写入默认预设"
  cp -f "$MODPATH/defaults/presets.json" "$DATADIR/presets.json" 2>/dev/null \
    || abort "! 写入默认预设失败，请检查 /data 剩余空间"
fi

# 清理上次运行残留
rm -f "$DATADIR/worker.pid" 2>/dev/null
rm -f "$DATADIR/supervisor.pid" 2>/dev/null
rm -f "$DATADIR/ipc/control.sock" 2>/dev/null

# ---------- 6. 自带 APP 说明 ----------
# 模块不内置 APP（APP 为独立组件，单独分发）
ui_print "- 配套 APP 为独立组件（本模块不含 APK）"
ui_print "  如需 APP：请从项目发布页单独下载安装"

# ---------- 7. 收尾 ----------
ui_print " "
ui_print "  ✓ 安装完成"
ui_print "  重启后生效，或在管理器打开模块 WebUI"
ui_print " "
