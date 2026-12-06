#!/system/bin/sh
# ============================================================
#  full-deploy.sh —— 把打包产物**完整**部署到设备模块目录
#
#  # 为什么需要它
#
#  开发时常常只推二进制（`bin/hyperpower`），于是 webroot 与 shell 脚本
#  还是旧版本 —— 用户看到的现象就是"**模块没更新**"。
#  本脚本按 zip 内容**全覆盖**，保证设备与产物逐字节一致。
#
#  # 为什么先停进程
#
#  Linux 不允许写入正在执行的可执行文件。不停进程就覆盖 `bin/hyperpower`
#  会报 `Text file busy`，而且**部分文件已被覆盖、部分是旧的** ——
#  这种半更新状态比不更新更难排查。
# ============================================================

set -e

# ⚠️ 模块目录名 = `module.prop` 的 `id`（KernelSU 用 id 作目录名）
#    当前 id 为 `a_hyperpower`（`a_` 前缀是为了在模块列表里排序靠前）
#
# ⚠️ 数据目录（`/data/adb/hyperpower`）**与模块 id 无关**，本脚本不碰它，
#    因此改 id 或重装模块都不会丢配置/档案/历史。
MOD=/data/adb/modules/a_hyperpower
LEGACY_MODS="/data/adb/modules/a_thermo_charge /data/adb/modules/thermo_charge"

# 必须显式指定裸版本号，避免按目录枚举/字典序误选旧 zip。
is_release_version() {
  printf '%s\n' "$1" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
}

verify_checksum_tree() {
  _root=$1
  _list="$_root/checksum.sha256"
  if [ ! -f "$_list" ]; then
    echo "    ✗ 缺少 checksum.sha256：$_root"
    return 1
  fi

  _ok=0
  _bad=0
  _line_no=0
  while IFS= read -r _line || [ -n "$_line" ]; do
    _line_no=$((_line_no + 1))
    [ -z "$_line" ] && continue
    _hash=${_line%% *}
    _path=${_line#* }
    _path=${_path# }
    if [ "$_hash" = "$_line" ] || [ -z "$_path" ]; then
      echo "    ✗ checksum 清单第 $_line_no 行格式错误"
      _bad=$((_bad + 1))
      continue
    fi
    case "$_hash" in
      *[!0-9a-fA-F]*|'')
        echo "    ✗ checksum 清单第 $_line_no 行哈希格式错误"
        _bad=$((_bad + 1))
        continue
        ;;
    esac
    if [ "${#_hash}" -ne 64 ]; then
      echo "    ✗ checksum 清单第 $_line_no 行哈希长度错误"
      _bad=$((_bad + 1))
      continue
    fi
    case "$_path" in
      /*|..|../*|*/../*|*/..|.|./*|*/./*)
        echo "    ✗ checksum 清单第 $_line_no 行路径越界或未规范化：$_path"
        _bad=$((_bad + 1))
        continue
        ;;
    esac
    _file="$_root/$_path"
    if [ ! -f "$_file" ]; then
      echo "    ✗ 缺失：$_path"
      _bad=$((_bad + 1))
      continue
    fi
    _actual=$(sha256sum "$_file" 2>/dev/null | awk '{print $1}')
    if [ "$_actual" = "$_hash" ]; then
      _ok=$((_ok + 1))
    else
      echo "    ✗ 不匹配：$_path"
      _bad=$((_bad + 1))
    fi
  done < "$_list"

  if ! awk '
    {
      sub(/^[^[:space:]]+[[:space:]]+/, "", $0)
      if ($0 == "" || seen[$0]++) duplicate = 1
    }
    END { if (NR == 0 || duplicate) exit 1 }
  ' "$_list"; then
    echo "    ✗ checksum 清单为空或包含重复路径"
    _bad=$((_bad + 1))
  fi
  _file_count=$(find "$_root" -type f ! -path "$_list" | wc -l | tr -d ' ')
  if [ "$_bad" -ne 0 ] || [ "$_ok" -eq 0 ] || [ "$_ok" -ne "$_file_count" ]; then
    echo "    ✗ checksum 校验失败（$_ok 项一致，$_bad 项失败；文件数 $_file_count）"
    return 1
  fi
  echo "    ✓ checksum 校验通过（$_ok 项）"
  return 0
}

cleanup_stage() {
  # 只清理本次成功创建的暂存目录；PID 重用碰到旧目录时必须保留它。
  if [ "${_stage_owned:-0}" != "1" ]; then return 0; fi
  case "$STAGE" in
    "$STAGE_ROOT"/hyperpower_stage.*)
      if [ -d "$STAGE" ]; then rm -rf "$STAGE"; fi
      ;;
  esac
  _stage_owned=0
  return 0
}

run_self_test() {
  _tmp=$(mktemp -d "${TMPDIR:-/tmp}/hyperpower-full-deploy.XXXXXX") || return 1
  trap 'rm -rf "$_tmp"' 0

  is_release_version "1.2.0" || return 1
  if is_release_version "1.2" || is_release_version "01.2.0" || is_release_version "../1.2.0" || is_release_version "1.2.0;id"; then
    echo "✗ 版本参数校验未拒绝非法值"
    return 1
  fi

  mkdir -p "$_tmp/good/bin" "$_tmp/active" || return 1
  STAGE_ROOT=$_tmp
  STAGE="$STAGE_ROOT/hyperpower_stage.preexisting"
  mkdir "$STAGE" || return 1
  _stage_owned=0
  cleanup_stage
  [ -d "$STAGE" ] || { echo "✗ 不属于本次运行的暂存目录被清理"; return 1; }
  STAGE="$STAGE_ROOT/hyperpower_stage.owned"
  mkdir "$STAGE" || return 1
  _stage_owned=1
  cleanup_stage
  [ ! -e "$STAGE" ] || { echo "✗ 本次暂存目录未清理"; return 1; }
  _stage_owned=0
  printf 'fixture-binary\n' > "$_tmp/good/bin/hyperpower" || return 1
  printf 'preserve-me\n' > "$_tmp/active/sentinel" || return 1
  _hash=$(sha256sum "$_tmp/good/bin/hyperpower" | awk '{print $1}') || return 1
  printf '%s  bin/hyperpower\n' "$_hash" > "$_tmp/good/checksum.sha256" || return 1
  verify_checksum_tree "$_tmp/good" >/dev/null || return 1
  printf 'unlisted\n' > "$_tmp/good/unlisted" || return 1
  if verify_checksum_tree "$_tmp/good" >/dev/null 2>&1; then
    echo "✗ 清单未覆盖的文件未被拒绝"
    return 1
  fi
  rm -f "$_tmp/good/unlisted" || return 1
  printf '%s  bin/hyperpower\n%s  bin/hyperpower\n' "$_hash" "$_hash" > "$_tmp/good/checksum.sha256" || return 1
  if verify_checksum_tree "$_tmp/good" >/dev/null 2>&1; then
    echo "✗ 重复路径 fixture 未被拒绝"
    return 1
  fi
  printf '%s  bin/hyperpower\n' "$_hash" > "$_tmp/good/checksum.sha256" || return 1

  printf 'tampered\n' > "$_tmp/good/bin/hyperpower" || return 1
  if verify_checksum_tree "$_tmp/good" >/dev/null 2>&1; then
    echo "✗ 被篡改的 fixture 未被拒绝"
    return 1
  fi
  printf '%s  missing/file\n' "$_hash" > "$_tmp/good/checksum.sha256" || return 1
  if verify_checksum_tree "$_tmp/good" >/dev/null 2>&1; then
    echo "✗ 缺失文件 fixture 未被拒绝"
    return 1
  fi
  printf '%s  ../active/sentinel\n' "$_hash" > "$_tmp/good/checksum.sha256" || return 1
  if verify_checksum_tree "$_tmp/good" >/dev/null 2>&1; then
    echo "✗ 越界路径 fixture 未被拒绝"
    return 1
  fi
  grep -qx 'preserve-me' "$_tmp/active/sentinel" || return 1
  echo "✓ full-deploy 离线自检通过（版本格式 / 正常哈希 / 清单覆盖与重复项 / 篡改 / 缺文件 / 越界路径 / 暂存目录归属 / sentinel 保留）"
}

if [ "$#" -eq 1 ] && [ "$1" = "--self-test" ]; then
  run_self_test
  exit $?
fi

if [ "$#" -ne 1 ] || ! is_release_version "$1"; then
  echo "用法：$0 <版本号>（例如：$0 1.1.5）；离线检查：$0 --self-test" >&2
  exit 2
fi
VERSION=$1
ZIP="/data/local/tmp/HyperPower-v${VERSION}.zip"
STAGE_ROOT=/data/local/tmp
STAGE="$STAGE_ROOT/hyperpower_stage.$$"
_stage_owned=0
trap cleanup_stage 0

prepare_stage() {
  if [ ! -f "$ZIP" ]; then
    echo "✗ 找不到指定版本的 zip：$ZIP" >&2
    return 1
  fi
  if [ -e "$STAGE" ]; then
    echo "✗ 暂存路径已存在，拒绝覆盖：$STAGE" >&2
    return 1
  fi
  if ! mkdir "$STAGE"; then
    echo "✗ 无法独占创建暂存路径：$STAGE" >&2
    return 1
  fi
  _stage_owned=1
  if ! unzip -o -q "$ZIP" -x 'META-INF/*' -d "$STAGE"; then
    echo "✗ zip 解包失败：$ZIP" >&2
    return 1
  fi
  if [ ! -f "$STAGE/module.prop" ]; then
    echo "✗ zip 缺少 module.prop：$ZIP" >&2
    return 1
  fi
  _staged_version=$(awk -F= '$1 == "version" { print $2; exit }' "$STAGE/module.prop")
  if [ "$_staged_version" != "$VERSION" ]; then
    echo "✗ 指定版本 $VERSION 与 zip 内 version=${_staged_version:-缺失} 不一致" >&2
    return 1
  fi
  if ! verify_checksum_tree "$STAGE"; then
    echo "✗ 暂存包校验失败；现有模块和旧模块目录尚未触碰" >&2
    return 1
  fi
  return 0
}

# 先校验版本、解包并验证全部 SHA-256。校验通过前不停止进程、不删除/覆盖模块。
echo "==> 预检 HyperPower-v${VERSION}.zip（尚未修改设备模块）"
if ! prepare_stage; then
  exit 1
fi



# ============================================================
#  ① 停进程
# ============================================================
echo "==> ① 停掉进程"
# ⚠️ 必须匹配**可执行路径**，不能只匹配裸名字：
#    模块目录 `/data/adb/modules/a_hyperpower` 本身就含 "hyperpower"，
#    裸 `pkill -f hyperpower` 会误杀正在访问模块目录的 shell（含本脚本）。
# ⚠️ 旧版二进制名是 `bin/thermo`（2026-11-01 改名）。升级时必须一并清理，
#    否则旧 supervisor/worker 会与新进程**双写** sysfs（违反 R1）。
PROC_PATTERNS="$MOD/bin/hyperpower worker
$MOD/bin/hyperpower supervisor
$MOD/bin/thermo worker
$MOD/bin/thermo supervisor"
for old in $LEGACY_MODS; do
  PROC_PATTERNS="$PROC_PATTERNS
$old/bin/hyperpower worker
$old/bin/hyperpower supervisor
$old/bin/thermo worker
$old/bin/thermo supervisor"
done

echo "$PROC_PATTERNS" | while IFS= read -r _pat; do
  [ -n "$_pat" ] && pkill -f "$_pat" 2>/dev/null || true
done
sleep 2

LEFT=$(echo "$PROC_PATTERNS" | while IFS= read -r _pat; do
  [ -n "$_pat" ] && pgrep -f "$_pat" 2>/dev/null
done | wc -l | tr -d ' ')

if [ "$LEFT" = "0" ]; then
  echo "    ✓ 已全部停止"
else
  echo "    ⚠️ 仍有 $LEFT 个进程，尝试强杀"
  echo "$PROC_PATTERNS" | while IFS= read -r _pat; do
    [ -n "$_pat" ] && pkill -9 -f "$_pat" 2>/dev/null || true
  done
  sleep 2
  LEFT=$(echo "$PROC_PATTERNS" | while IFS= read -r _pat; do
    [ -n "$_pat" ] && pgrep -f "$_pat" 2>/dev/null
  done | wc -l | tr -d ' ')
  if [ "$LEFT" != "0" ]; then
    echo "✗ 仍有 $LEFT 个 hyperpower/thermo 进程存活；中止部署，不覆盖模块目录" >&2
    exit 1
  fi
fi

# ============================================================
#  ①B 清理旧 id 的模块目录（**改名迁移的必需步骤**）
# ============================================================
#
# # 为什么必须删掉旧目录
#
# KernelSU 用 `module.prop` 的 `id` 作为模块目录名。改 id 后若旧目录还在，
# 就会出现**两个模块目录并存**：
#
# | 目录 | 状态 |
# |---|---|
# | `/data/adb/modules/thermo_charge` | 旧的（含旧 id 的 module.prop） |
# | `/data/adb/modules/a_hyperpower` | 新的 |
#
# 后果**不是**"显示两个模块"这么简单 —— 两个目录各有一份
# `service.sh`，开机时会**各拉一个 supervisor**，于是两个 worker
# 同时往同一批充电节点写入、互相覆盖，控制彻底错乱。
#
# # 为什么只删旧模块代码目录、不走 uninstall.sh
#
# 旧版 `uninstall.sh` 会**删除 `/data/adb/hyperpower` 数据目录**。
# 本脚本只清理旧模块代码目录；配置 / 设备档案 / 充电历史位于独立的数据目录，必须保留。
# 绝不 source/执行旧模块的卸载脚本。此清理仅在新 zip 版本与 checksum 已预检通过后执行。
echo ""
echo "==> ①B 清理旧 id 的模块目录"
for old in $LEGACY_MODS; do
  if [ -d "$old" ]; then
    # 顺带保住用户数据：确认数据目录存在，避免"删完才发现数据也没了"
    if [ -d /data/adb/hyperpower ]; then
      echo "    ⚠️ 发现旧模块目录：$old"
      echo "       数据目录 /data/adb/hyperpower 保留（配置与档案不丢）"
    else
      echo "    ⚠️ 发现旧模块目录：$old（数据目录不存在，无可保留）"
    fi
    rm -rf "$old"
    echo "    ✓ 已删除旧目录（未执行其 uninstall.sh，故数据目录未受影响）"
  fi
done
echo "    （检查清单：$LEGACY_MODS）"

# ============================================================
#  ② 使用已完成 checksum 校验的暂存包
# ============================================================
echo ""
echo "==> ② 使用已预检暂存包"
CNT=$(find "$STAGE" -type f | wc -l | tr -d ' ')
echo "    已校验 $CNT 个文件；源包版本与显式参数一致"

# ============================================================
#  ③ 覆盖
# ============================================================
#
# 🔴 这里必须区分「目录」与「文件」—— 踩过的坑：
#
#   `cp -a src/defaults dst/` 在 `dst/defaults` **已存在**时，
#   会把源目录复制成 `dst/defaults/defaults`（**嵌套**），
#   而不是覆盖 `dst/defaults` 的内容！
#
#   真机表现（2026-10-13）：
#
#     defaults/
#     ├── config.json        ← 旧的，一直没被更新
#     └── defaults/config.json  ← 新的悄悄出现在这里
#
#   ⇒ `checksum.sha256` 校验报「2 项不一致」，而且**部署脚本
#     每一条都打了 ✓** —— 最难排查的一类：失败被成功日志掩盖。
#
#   ⇒ 修法：**目录一律「先删后拷」**。
#     这同时解决了另一个老问题：旧产物里已不存在的文件会残留
#     （原先只能靠 ④ 的废弃清单逐个列，现在目录级自动清干净）。
#
#   ⚠️ `cp -a "$item"/. "$MOD/bin/"`（带 `/.` 且结尾斜杠）是**正确**
#      的写法，但为了统一与彻底，这里不再特判 —— 所有目录同一条路径。
echo ""
echo "==> ③ 覆盖到模块目录"
mkdir -p "$MOD"

for item in "$STAGE"/*; do
  name=$(basename "$item")
  if [ -d "$item" ]; then
    # 目录：整体替换（先删后拷）
    rm -rf "$MOD/$name"
    cp -a "$item" "$MOD/$name"
    n=$(find "$MOD/$name" -type f | wc -l | tr -d ' ')
    echo "    ✓ $name/（$n 个文件）"
  else
    # 文件：直接覆盖（`cp -a` 对已存在的文件是正常覆盖）
    cp -a "$item" "$MOD/$name"
    echo "    ✓ $name"
  fi
done

# ============================================================
#  ④ 清扫已废弃的文件
# ============================================================
#
# ⚠️ 覆盖式部署**不会删除**不在 zip 里的文件。
#    历史上的废弃文件会一直残留 —— 例如 `action.sh` 会继续让
#    管理器显示左侧的 Action 按钮（即使模块已不再提供该功能）。
#
# 这里显式列出"曾经存在但已废弃"的路径。
echo ""
echo "==> ④ 清扫已废弃文件"
DEPRECATED="action.sh"
for f in $DEPRECATED; do
  if [ -e "$MOD/$f" ]; then
    rm -rf "$MOD/$f"
    echo "    ✓ 已删除废弃文件：$f"
  fi
done
echo "    （清单：$DEPRECATED）"

# ============================================================
#  ⑤ 权限
# ============================================================
echo ""
echo "==> ⑤ 设置权限"
chmod 755 "$MOD/bin/hyperpower" "$MOD/bin/ctl" "$MOD/bin/daemon" 2>/dev/null || true
chmod 644 "$MOD/module.prop" 2>/dev/null || true
for s in service.sh uninstall.sh post-fs-data.sh; do
  [ -f "$MOD/$s" ] && chmod 755 "$MOD/$s"
done
# ⚠️ webroot 的权限与 SELinux context 由管理器负责，这里只保证可读
chmod -R 755 "$MOD/webroot" 2>/dev/null || true
echo "    ✓ 已完成"

# ============================================================
#  ⑤ 覆盖后复核（源包已在任何模块改动前校验）
# ============================================================
echo ""
echo "==> ⑥ 复核已部署文件"
if ! verify_checksum_tree "$MOD"; then
  echo "✗ 部署后的文件校验失败；为避免运行不完整模块，不启动 supervisor" >&2
  exit 1
fi

# ============================================================
#  ⑥ 启动
# ============================================================
echo ""
echo "==> ⑦ 启动进程"
nohup "$MOD/bin/hyperpower" supervisor >/dev/null 2>&1 &
sleep 4
ps -A -o PID,PPID,STAT,ARGS 2>/dev/null | grep hyperpower | grep -v grep | sed 's/^/    /'

# ============================================================
#  ⑦ 文件清单（供核对）
# ============================================================
echo ""
echo "==> ⑧ 更新后的文件时间戳"
ls -la "$MOD" | sed 's/^/    /'
echo ""
ls -la "$MOD/bin" | sed 's/^/    /'
echo ""
ls -la "$MOD/webroot" "$MOD/webroot/assets" 2>/dev/null | sed 's/^/    /'

# ============================================================
#  ⑧ 清理
# ============================================================
#
# ⚠️ **保留 zip**，只清暂存区。
#
#   旧版把 zip 一起删了，后果是「每部署一次就得重新 push」——
#   而排错时往往要连跑好几次，每次都要 adb push 656 KB，很烦。
#
#   zip 放在 `/data/local/tmp`，**重启后由系统自动清空**，
#   不必由本脚本操心。
echo ""
echo "==> ⑨ 清理暂存区（保留 zip）"
rm -rf "$STAGE"
echo "    ✓ 已清理暂存区"
echo "    · zip 保留在 $ZIP（可直接重跑本脚本）"
