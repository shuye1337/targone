# targone

Rust 项目的 `target/` 目录用久了很容易涨到几十 GB。`targone` 用来清理和压缩它：不用改 `rustc`，不让现有构建缓存失效，处理完后 `cargo`、`rustc` 和 IDE 都能直接读取。

工具提供两档：

- `clean`（清理）：删掉过期的构建产物和多余的增量缓存，不动保留下来的文件。
- `slim`（瘦身）：先做清理，再用系统透明压缩（目前支持 Windows NTFS）压小活跃产物。如果分区或系统不支持，会自动跳过这一步。

## 实测效果

在一个同时留有 Rust `1.95.0` 旧产物和 `1.101.0` 新产物的中型桌面项目（44,118 个文件，Windows NTFS）上实测：

| 阶段 | 实际磁盘占用 | 耗时 | 随后 `cargo build` |
| --- | ---: | ---: | --- |
| 初始状态 | 24.09 GiB | — | — |
| 执行 `targone clean --yes` | 5.89 GiB（-18.19 GiB） | 8.7 s | 0 个 crate 重编 |
| 执行 `targone slim --yes` | 2.44 GiB（-3.45 GiB） | 9.9 s | 0 个 crate 重编 |
| 再次执行 `targone slim --yes` | 2.44 GiB（未重复压缩） | 1.2 s | — |

清理前的只读盘点在热缓存下用时约 2.5～2.8 秒。

## 安装

需要 Rust 工具链（1.89 及以上）：

```bash
cargo build --release
```

编译后，把 `target/release/` 下的 `targone` 和 `targone-wrap`（Windows 带 `.exe` 后缀）放到 `PATH` 目录即可。之后也可以用 `cargo targone` 调用。

## 常用用法

先看统计和待处理清单，这一步不会修改任何文件：

```bash
targone status
targone clean --dry-run
targone slim --dry-run
```

确认没问题后再执行（终端里会先显示汇总并让你确认；加上 `--yes` 会跳过确认）：

```bash
targone clean --yes
targone slim --yes
```

`slim` 默认使用 `xpress8k` 压缩。想换压缩档位可以加 `--algorithm`（支持 `xpress4k`、`xpress8k`、`xpress16k`、`lzx`）：

```bash
targone slim --algorithm xpress16k --yes
```

## 配置

运行 `targone init` 会在当前目录生成 `targone.toml`；加 `--global` 可以生成全局配置。常用的配置项：

```toml
[general]
default_mode = "clean"          # "clean" | "slim"

[gc]
enabled = true
stale_toolchain_grace_days = 7  # 旧版本工具链或遗留产物的保留天数
clean_legacy_layout = true      # 已有新版 Cargo 目录布局时清理旧布局
clean_orphans = true            # 清理不再使用的顶层产物
# max_idle_days = 90            # 不填或填 0 时，不会仅因太久没动就删除当前工具链缓存
keep_packages = []              # 永不删除的包名列表

[incremental]
enabled = true
keep_sessions = 1               # 每个 crate 保留的最新增量缓存份数

[compress]
enabled = true                  # 仅在 slim 档生效
algorithm = "xpress8k"          # "xpress4k" | "xpress8k" | "xpress16k" | "lzx"
min_size_bytes = 65536
min_age_secs = 300              # 刚改过的增量文件先不压
threads = 0                     # 0 表示自动

[dedup]
enabled = false                 # 可选硬链接去重，默认关闭
min_size_bytes = 262144
strict_mtime = true

[auto]
enabled = false                 # 开启后配合 targone-wrap 在后台自动清理
mode = "clean"                  # "clean" | "slim"
max_size_gb = 8.0               # 超过这个体积才执行
min_interval_secs = 3600        # 两次自动运行的最短间隔
lock_wait_secs = 300            # 等待当前编译结束的最长秒数
```

参数优先级：命令行参数 > 项目 `targone.toml`（或 `--config` 指定文件）> 全局配置 > 默认值。支持 `--json` 输出结构化结果，方便脚本调用。

## 自动清理（可选）

如果希望平时编译完顺手自动控制体积，运行 `targone init --with-wrapper`，把输出的片段加到项目的 `.cargo/config.toml`：

```toml
[build]
rustc-wrapper = "targone-wrap"
```

然后在 `targone.toml` 里把 `[auto].enabled` 改为 `true`。之后：

- 正常编译不受影响，即使 `targone` 出错也不会让编译失败。
- `targone-wrap` 会顺带记录哪些依赖仍在使用，方便识别切换 feature、编译参数或依赖版本后留下的旧产物。
- 体积超过阈值且冷却时间已过时，会在后台等当前编译结束再自动跑一次 `clean` 或 `slim`。

需要排查问题时可以临时设置环境变量 `TARGONE_DEBUG=1`。

## 注意事项

- **平台支持**：v1 的透明压缩目前只支持 Windows NTFS；Linux 和 macOS 可以正常用 `status` 和 `clean`，跑 `slim` 会跳过压缩并给出提示。
- **不会和编译撞车**：执行前会检查 Cargo 锁文件，发现正在编译或检查时会自动跳过对应目录。
- **硬链接去重默认关闭**：实测同一个 `target/` 里能额外去重的重复文件不到 1%（Cargo 自身已经硬链接了一批产物），且硬链接共享同一个文件实体有一定副作用，因此默认不开；需要的话可以加 `--with-dedup` 或在配置中开启。
- **保留范围**：默认不会删掉当前工具链里长期未修改的活跃依赖，也不会删掉与 `.rlib` 成对的 `.rmeta`。
- **其他常用参数**：`--target-dir <path>`（指定目标目录）、`--verbose`（列出完整待处理路径）、`--force-legacy` / `--drop-old-rustc`（忽略宽限期立即清理旧布局或旧工具链产物）、`--max-size-check <gb>`（仅在超过阈值时执行）。

## 开发与文档

```bash
cargo test --offline
cargo build --offline --release
```

设计细节与实现方案见 [docs/specs/2026-12-26-targone-design.md](docs/specs/2026-12-26-targone-design.md) 和 [docs/plans/2026-12-26-targone-v1.md](docs/plans/2026-12-26-targone-v1.md)。
