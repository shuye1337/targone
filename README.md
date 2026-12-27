# targone

`targone` 用来缩减 Cargo `target/` 目录体积，不修改 `rustc` 或 `cargo`，也不会让活跃构建缓存失效。它分为两档：

- `clean`（清理挡）：删除确认过期或孤立的构建单元与多余增量缓存。不依赖文件系统特性，也不改动保留文件的内容和存储属性。
- `slim`（瘦身挡）：在 `clean` 基础上，叠加操作系统级透明压缩（Windows NTFS WOF）和默认关闭的可选硬链接去重（`dedup`）。运行前会探测文件系统能力，不支持时跳过并在报告中说明原因。

处理后的 `target/` 目录可以直接被 `rustc`、`cargo` 和 `rust-analyzer` 读取，不需要在编译前额外解包。

## 实测效果

测试对象为 `D:\project\Rust\AnyEasier\target`（Windows NTFS，`rustc 1.95.0` 遗留产物与 `rustc 1.101.0` 新版 v2 布局混存，初始 44,118 个文件）：

| 阶段 | 逻辑总大小 | 唯一逻辑占用 | 实际磁盘占用 | 压缩文件数 | 耗时 | 随后 `cargo build --offline` |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| 初始状态 | 28.43 GiB | 24.09 GiB | 24.09 GiB | 0 | — | — |
| 执行 `targone clean --yes` | — | 5.89 GiB | 5.89 GiB（-18.19 GiB） | 0 | 8.70 s | 5.12 s，0 个 crate 重编 |
| 执行 `targone slim --yes`（`xpress8k`） | 6.45 GiB | 5.89 GiB | 2.44 GiB（-3.45 GiB） | 2,463 | 9.92 s | 0.80 s，0 个 crate 重编 |
| 再次执行 `targone slim --yes` | 6.45 GiB | 5.89 GiB | 2.44 GiB（0 B 重压） | 2,463 | 1.16 s | — |

说明：

- 实盘清理前对 44,118 个文件执行只读热缓存盘点耗时：`status` 2.78 s，`clean --dry-run` 2.47 s，`slim --dry-run` 2.60 s。
- `clean` 阶段清掉了 `legacy-v1`（384 项，15.72 GiB 逻辑引用）、改完 `crate-type` 后残留的顶层孤儿产物（8 项，2.56 GiB，含 2.27 GiB 的 `anyeasier_lib.lib`）、过期增量目录（123 项，3.61 GiB）和多余 `s-*` session（24 项，99.71 MiB）。由于部分旧文件之间本来存在硬链接，实际释放的磁盘空间是 18.19 GiB。
- `slim` 阶段压缩耗时 8.14 s，跳过 9 个文件（共 24.45 MiB）。第二次执行 `slim` 时压缩步骤耗时 35 ms，全部已压缩文件直接跳过。
- `AnyEasier` 的 `release/` 等其他 profile 仍然保留，未在 `clean` 阶段误删；因此盘点结果中的布局仍显示为 `Mixed`。

## 安装与构建

需要 Rust 工具链（`File::try_lock()` 依赖 Rust 1.89+，项目当前在 `rustc 1.101.0` 上验证）：

```bash
cargo build --release
```

产物位于 `target/release/`（Windows 上带 `.exe` 后缀）：

- `targone`：主 CLI 工具，也兼容 `cargo targone` 子命令调用。
- `targone-wrap`：供 Cargo `[build] rustc-wrapper` 使用的轻量包装入口。

将这两个二进制放到 `PATH` 目录中即可直接调用。

## 快速上手

先只读盘点，不会创建任何文件或锁：

```bash
targone status
targone clean --dry-run --verbose
targone slim --dry-run
```

确认无误后执行清理或瘦身（交互终端下未传 `--yes` 时会先按类别汇总并询问 `[y/N]`）：

```bash
targone clean --yes
targone slim --yes
targone slim --algorithm xpress16k --yes
```

在项目根目录生成默认配置（并打印 `rustc-wrapper` 配置片段）：

```bash
targone init --with-wrapper
```

若要使用全局配置，运行 `targone init --global`。配置文件已存在时，`init` 会拒绝覆盖。

## 常用命令与参数

通用参数：`--target-dir <path>`、`--config <path>`、`--json`（`schema_version: 1`）。

| 命令 | 说明 | 常用参数 |
| --- | --- | --- |
| `targone status` | 只读统计逻辑大小、唯一占用、实际磁盘占用、布局类型、文件系统能力与可回收/可压缩估算 | 通用参数 |
| `targone clean` | 执行 `gc` 与 `incremental` 清理 | `--dry-run`、`--verbose`、`--yes` / `-y`、`--quiet` / `-q`、`--force-legacy`、`--drop-old-rustc`、`--max-size-check <gb>` |
| `targone slim` | 在 `clean` 基础上执行透明压缩（以及显式开启时的 `dedup`） | 同 `clean`，另加 `--algorithm <xpress4k\|xpress8k\|xpress16k\|lzx>`、`--with-dedup` |
| `targone init` | 生成默认 `targone.toml` | `--global`、`--with-wrapper` |
| `targone wrap <rustc> [args...]` | 手动包装 `rustc` 调用（与 `targone-wrap` 逻辑相同） | — |

未传 `--target-dir` 时，按 `CARGO_TARGET_DIR`（相对路径按当前工作目录 `cwd` 解析，与 Cargo 行为一致）到 `<workspace_root>/target` 的顺序查找。

## 配置说明

配置按以下顺序覆盖：内置默认值 → 全局配置（Windows 为 `%APPDATA%\targone\config.toml`，Unix 为 `$XDG_CONFIG_HOME/targone/config.toml` 或 `$HOME/.config/targone/config.toml`）→ 项目级 `targone.toml`（或 `--config` 指定路径）→ CLI 参数。

项目配置从 `cwd` 向上查找至最近的 Cargo workspace 根（识别 `[workspace].exclude`），即使 `CARGO_TARGET_DIR` 指向项目外部也能命中。仅当 `cwd` 不在任何 Cargo 项目内时，才回退到从 `--target-dir` 的父目录向上查找。

默认 `targone.toml`：

```toml
[general]
default_mode = "clean"          # "clean" | "slim"

[gc]
enabled = true
stale_toolchain_grace_days = 7  # 旧 rustc 组、遗留 v1 与顶层孤儿的宽限天数
clean_legacy_layout = true      # 仅在 Mixed（v2 单元已存在）时清理遗留 v1
clean_orphans = true            # 清理顶层孤儿产物
# max_idle_days = 90            # 不设或设为 0 时，活跃 rustc 组内的单元不会因空闲被删
keep_packages = []              # 永不删除的包名白名单

[incremental]
enabled = true
keep_sessions = 1               # 每个目录保留最新且已完整落盘的 s-* session 数

[compress]
enabled = true                  # 仅在 slim 挡生效
algorithm = "xpress8k"          # "xpress4k" | "xpress8k" | "xpress16k" | "lzx"
min_size_bytes = 65536          # 64 KiB
min_age_secs = 300              # 跳过 5 分钟内刚修改的增量缓存文件
threads = 0                     # 0 表示 clamp(cpu_count / 2, 1, 4)

[dedup]
enabled = false                 # 仅在 slim 挡生效，默认关闭
min_size_bytes = 262144         # 256 KiB
strict_mtime = true

[auto]
enabled = false                 # 是否由 targone-wrap 在后台自动触发
mode = "clean"                  # "clean" | "slim"
max_size_gb = 8.0               # 唯一逻辑占用达到阈值时才执行
min_interval_secs = 3600        # 冷却时间，仅在后台 worker 拿锁执行完后写入
lock_wait_secs = 300            # 后台等待 Cargo 释放锁的最长秒数
```

在项目配置中把 `gc.max_idle_days` 设为 `0`，可以覆盖全局配置里设置的空闲驱逐天数。

## 可选：`targone-wrap` 精确追踪与自动触发

Cargo 的 `rustc-wrapper` 只接收单个可执行文件路径，因此项目单独提供了 `targone-wrap`。在 `.cargo/config.toml` 中加入：

```toml
[build]
rustc-wrapper = "targone-wrap"
```

启用后的行为：

- 原样透传 `rustc` 的输入、输出与退出码。探测类调用（`-vV`、`--print`、`-` 等）与编译失败调用不记账。
- 编译成功时，向 `target/.targone/ledger.jsonl` 追加记录单元目录、依赖 `--extern` 路径、`OUT_DIR`/`-L` 路径及真实 `rustc` 版本信息。`gc` 随后基于根节点做传递闭包，既能保活长期未改但仍被引用的依赖，也能清理同一 `rustc` 下切换 feature / `RUSTFLAGS` / 依赖版本后脱离依赖图的旧单元。
- 仅当确认 `rustc` 路径不在 `CARGO_HOME/bin`（非 rustup proxy）内时，才会将 `rustc -vV` 结果按 `(canonical_path, size, mtime, RUSTUP_TOOLCHAIN)` 缓存到 `target/.targone/rustc-cache.json`。遇到无法展开的 `@response-file` 时会跳过本次记账，避免写入残缺依赖信息。
- 当 `[auto].enabled = true` 且距离上次自动运行已超过 `min_interval_secs` 时，`targone-wrap` 只做只读检查，并以无窗口、空标准流的分离方式拉起 `targone --auto-worker`。后台单实例 worker 会持 `worker.lock` 等待 Cargo 释放锁，执行完成（且未发生锁跳过或超时）后才写入 `last-auto-run`。
- `targone-wrap` 内部记账或拉起后台失败时不会中断编译；需要排查时可设置 `TARGONE_DEBUG=1`。

## 工作原理与安全边界

- **兼容 Cargo v1 与 v2 布局**：Rust 1.100+ 默认使用自包含的 `target/<profile>/build/<pkg>/<unit-id>/{fingerprint,out,run}/`（v2），`targone` 也可以识别并清理同一 profile 下的遗留 v1 布局（`deps/`、`.fingerprint/`、`build/<pkg>-<hash>/`）。
- **并发锁协议**：执行写操作前，按固定顺序尝试非阻塞独占锁定 `.cargo-artifact-lock`、`.cargo-build-lock` 与 `.cargo-lock`（已在 Cargo 1.101.0 上实测确认运行期同时持有这三个 `LockFileEx` 锁）；操作 `incremental/` 目录前还会检查 `s-*.lock`。
- **路径与符号链接检查**：删除、压缩或硬链接前会逐级检查路径组件，拒绝符号链接及越出 `target/` 的路径。
- **单文件逐个 WOF 压缩**：Windows 下只对已写完的文件调用 `FSCTL_SET_EXTERNAL_BACKING`（先用只读句柄探测 `is_wof_backed`，避免以写权限打开已压缩文件触发内核解压），不给目录启用 NTFS 继承压缩属性。遇到不可压缩文件（Win32 error 344）或无权访问的文件会跳过。
- **默认保守策略**：活跃 `rustc` 组内的单元默认不按空闲天数删除；解析失败或 `rustc` 哈希冲突的指纹目录标记为 `Unparsed` 并跳过；半量账本（可达依赖不在账本内）会自动跳过 `superseded-unit` 清理；不删除与 `.rlib` 成对存在的 `.rmeta` 文件。

## 局限与注意事项

- **透明压缩平台支持**：v1 仅在 Windows NTFS 上实现了 WOF 透明压缩后端；Linux / macOS 可正常使用 `status` 与 `clean`，执行 `slim` 时会提示不支持并跳过压缩步骤。
- **`dedup` 默认关闭**：在 `AnyEasier\target` 上实测未硬链接的完全重复文件（>= 256 KiB）共 200.76 MiB（< 1%），且硬链接共享同一个可变 inode（如果后续构建脚本原地覆写文件会同时影响另一端及其 `mtime`）。因此 `dedup` 仅在配置显式开启或传入 `--with-dedup` 时运行，并只扫描 `build/**/out/` 下排除 `.rlib`/`.rmeta`/`.exe`/`.dll`/`.pdb` 等产物后的文件，同时执行 fail-closed 的 `.d` 引用扫描与精确 `mtime` 相等校验。
- **外部布局依赖**：工具不解析 `.rlib`/`.rmeta`/`.bin` 内部格式，但依赖 Cargo 的目录布局与 `fingerprint/*.json` 的 `rustc` 字段。如果未来 Cargo 变更这些结构，受影响的单元会被保守跳过。
- **冷缓存首次盘点较慢**：`AnyEasier\target`（44,118 个文件）在操作系统文件缓存全冷时，首次 `status` 耗时取决于磁盘随机读速度；热缓存下在 3 秒以内。
- **已有 `target/` 上中途启用 `targone-wrap`**：若未先做全量重编，账本只覆盖后续新编译的单元；此时 `targone` 会检测到半量账本并跳过 `superseded-unit` 清理，避免误删未入账的传递依赖。

## 开发与测试

```bash
cargo test --offline
cargo build --offline --release
```

测试覆盖配置合并与发现、锁协议并发冲突、账本原子压缩与 fail-closed proxy 检测、单遍扫描与 `Unparsed` 跳过、可达闭包 GC 与增量 session 裁剪、Windows NTFS WOF 往返与幂等性、fail-closed `.d` 解析与跨 profile 硬链接锁检查，以及端到端 Cargo 零重编与实时 `build.rs` 锁阻塞场景。

详细设计与实现文档见 [docs/specs/2026-12-26-targone-design.md](docs/specs/2026-12-26-targone-design.md) 与 [docs/plans/2026-12-26-targone-v1.md](docs/plans/2026-12-26-targone-v1.md)。
