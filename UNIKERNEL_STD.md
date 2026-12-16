# Scarlet unikernel: Linux互換ABIの直接リンク・直接呼び出し

> **第11章が最新。** 第3〜10章のうち「スケジューラなしの単一タスク」「合成フレームでは待機できない」「待機は `EAGAIN`」「`SELECTED_DRIVERS`」「QEMU未実施」に関する記述と、第9・10章のサイズ表は、第11章で置き換えられた過去の記録である。

対象: ブランチ `work/unikernel-review` の作業ツリー（コミット・push はしていない）。第1段階の調査は `UNIKERNEL_REVIEW.md`、第2〜4段階および第5段階の経過は `UNIKERNEL_PHASE2.md` を参照。本書は 2026-12-16 の開発者方針に沿った Linux互換ABI 直接呼び出しの調査・設計・実装・測定・検証の記録である。事実と推測・提案を明記する。パスはリポジトリルート相対。

## 1. 方針と対象範囲

- **事実（前提）**: 主対象は Scarlet Native ではなく Linux互換ABI である。Linuxアプリが syscall 命令・トラップではなく、カーネルの Linux ABI ハンドラへ直接リンク・直接呼び出しで動く形を本命とする。
- **事実（前提）**: `user/lib/std`（scarlet-std）は Scarlet Legacy Standard-Library Facade であり、legacy no_std userland 用のレガシーである。今回 unikernel 対応の対象にしない。互換要否は「判断待ち」に記録する。
- **事実（前提）**: 現行 Scarlet Native アプリは Rust std アプリで、`scarlet-abi`、`scarlet-sys`（raw syscall）、`scarlet-rt`（Native runtime）、`scarlet-os`（型付き wrapper）を使う。Native は今回の主対象ではなく、比較・参照用の最小スライスに留める。
- **方針**: feature でモジュールを外せるだけでは不十分であり、アプリが実際に使う呼び出し関係に基づく到達可能性・DCE・インライン化・定数伝播が効く形であることを設計と検証の両方で扱う。

## 2. Linuxアプリ側の継ぎ目の現状

### 2.1 どの形の Linux バイナリを動かしているか

**事実**

- Buildroot の rootfs は musl ツールチェーンで生成される。`bundles/buildroot/tools/build_buildroot.sh:105` に `BR2_TOOLCHAIN_BUILDROOT_MUSL`、同 259/278 行に `aarch64-buildroot-linux-musl-g++` / `-gcc` がある。ホスト側のステージングは `bundles/buildroot/README.md:6-10` と `bundles/buildroot/bundle.nix:5-8` にあるとおり、外部リポジトリ `scarlet-bundle-linux` の release archive（rootfs / mozc）を取得する。
- AArch64 向けには Debian trixie の rootfs もある（`bundles/debian/bundle.nix:1-8`、AArch64 のみ公開）。Android は別途 `android-aarch64` ABI と `bundles/android/bundle.nix` を使う（`docs/abi/linux/status.md:18-24`）。
- Buildroot のユーザプログラム例（zathura / green / fbdoom / kvmtool）は `docs/abi/linux/userspace-artifacts.md:1-4` にあり、外部の Linux ツールチェーンでビルドされる。`user/tests/linux/README.md:1-8` の確認用 C プログラムは「対象アーキテクチャの通常の Linux コンパイラ」でビルドし、`thread-signals.c:13` は musl pthreads を使う。
- カーネルの ELF ローダは静的 `ET_EXEC` と動的 `PT_INTERP`（interpreter のロード、AT_BASE/AT_ENTRY/auxv）の両方を扱う（`kernel/src/task/elf_loader/mod.rs:3,632-753,761-924`）。Linux AArch64 ABI は interpreter パスをそのまま解決し（`kernel/src/abi/linux/aarch64/mod.rs:306`）、vDSO をプロセスへマップして `AT_SYSINFO_EHDR` を渡す（同 344 行、`kernel/src/abi/linux/aarch64/vdso.rs:1-10,132`）。RISC-V Linux ABI は interpreter 解決を行う（`kernel/src/abi/linux/riscv64/mod.rs:255`）が、AArch64 の vDSO に相当する実装はない。
- **事実**: このリポジトリ内に musl / glibc / bionic の libc ソースまたは syscall スタブのビルド規約はない。Buildroot / Debian / Android のユーザ空間は外部成果物として取り込まれる。リポジトリ内の `user/lib/scarlet-sys/src/arch/riscv.rs:9-62` と `aarch64.rs:5-58` の `ecall`/`svc` インライン asm は Scarlet Native の raw syscall 層であり、Linux ABI の libc スタブとは別物である。

### 2.2 syscall 発行の集約点と差し替えの境界

**事実（現状の Linux アプリ経路）**

- 通常の Linux アプリ（musl/glibc/bionic）では、libc の syscall ラッパーが最終的に `svc #0`（AArch64）または `ecall`（RISC-V）を発行し、カーネルのユーザトラップから `abi::syscall_dispatcher` に入る。カーネル側の入口は `kernel/src/abi/mod.rs:684-730`、AArch64 は `kernel/src/abi/linux/aarch64/mod.rs:110-139`、RISC-V64 は `kernel/src/abi/linux/riscv64/mod.rs:61-87`。
- Linux ABI の syscall 番号の集約点は `kernel/src/abi/linux/generic/mod.rs:630-642` の `dispatch_common_syscall` と `syscall_table!`（`kernel/src/abi/linux/generic/macros.rs:1-21`）。テーブルは実行時番号の `match` を展開し、各ハンドラを `fn(&mut LinuxAbi, &mut Trapframe) -> usize` で呼ぶ。
- **事実**: libc 側のソースはこのリポジトリの外にあり、このリポジトリ内に musl/glibc/bionic の syscall スタブ実装はない（`user/tests/linux/README.md` も外部コンパイラでビルドする）。**推測（一般的な libc 実装の知識。リポジトリ内ソースでは未確認）**: musl/glibc の内部 syscall 関数は hidden 内部シンボルで、公開関数ではないため、未改変の動的 libc に対するシンボル差し替えだけでは内部呼び出しを置換できない。動的リンクの libc/ld.so 自体も起動時に `mmap`/`brk`/`openat`/`read` 等を必要とする（`kernel/src/abi/linux/generic/mod.rs:642` 以降のテーブルに存在する syscall）。

**設計上の継ぎ目（提案・境界の明記）**

1. **最小 unikernel シムを直接リンクする（本命・今回の実装対象）**: unikernel アプリは static ビルドし、`_start`/初期化を含む小さな C または no_std Rust の shim が Linux libc 相当の最小関数（例: `write`, `read`, `clock_gettime`, `_exit`/`exit_group`）を提供し、カーネルが公開する C ABI 入口（`scarlet_unikernel_linux_write` 等）または Rust の型付き関数を直接呼ぶ。今回 `kernel/src/abi/linux/generic/direct.rs` にこの C ABI 入口を用意した。既存の Buildroot/Debian バイナリをそのまま置き換えるものではなく、unikernel 用に再ビルドしたアプリが対象である。
2. **libc 自体を改変する案**: musl/glibc の syscall スタブを `scarlet_unikernel_linux_syscall` 等へ差し替えるか、`__syscall` 相当を置き換える案。効果は大きいが、libc ソース・ツールチェーン・dynamic loader 側の変更が必要で、このリポジトリ内では完結しない。外部境界として残す。
3. **動的リンク済み既存バイナリをそのまま直接リンクする案**: `PT_INTERP` の libc/ld.so が要求する `mmap`・`brk`・`openat`・`futex` 等の広い syscall と、共有ライブラリの再配置・TLS・シグナルを必要とするため、今回の最小縦切りでは扱わない。通常の Linux Environment（トラップ経路）で動かし続ける。
4. **トラップ命令のバイナリパッチ案**: 不採用。命令列の書き換えは ABI 契約・保守性・ELF ローダとの整合が壊れ、呼び出し関係に基づく型付き最適化も得られない。

**境界の要約**: 今回の変更はカーネル側の直接入口、カーネル内ハンドラの Trapframe 非依存化、単一タスク・共有アドレス空間の最小文脈、およびその検証まで。外部ツールチェーン・libc ソースの改変、Buildroot/Debian の既存バイナリの再ビルド、動的リンカ対応は別作業である。

## 3. カーネル側の受け口と暗黙前提

### 3.1 現行のトラップ経路（変更しない対象）

**事実**

- `abi::syscall_dispatcher`（`kernel/src/abi/mod.rs:684-730`）は、`mytask().unwrap()`、Trapframe からの PC と syscall 番号、breadcrumb、`record_syscall_entry`、`scarlet_abi::decode_native_call` かタスクの ABI 解決（PC によるモジュール選択）、`execution_denial`（Shield/seccomp 制限、`abi/mod.rs:732` 以降）、`abi_module.handle_syscall`、`finish_exec_dispatch`、`process_deferred_exit_request`、`record_syscall_exit` を実行する。
- Linux の arch 別 `handle_syscall` は Trapframe から番号を取り、signal state を task に bind し、`dispatch_common_syscall` を呼び、`deliver_pending_signals`、arch 固有 syscall（AArch64 は `deliver_pending_handler`、RISC-V は `dispatch_arch_syscall`）を処理し、未知番号は `unsupported_syscall` で `-ENOSYS` を返す（`abi/linux/aarch64/mod.rs:110-139`、`riscv64/mod.rs:61-87`）。
- 各ハンドラは `Trapframe` の引数取得、PC 更新（`trapframe.increment_pc_next`）、`mytask()`、`copy_from_user`/`copy_to_user`、handle/fd テーブル、Shield/credentials、シグナル状態、必要に応じて scheduler/waker/VM を使う。エラーは `errno::to_result` で正の errno を `wrapping_neg` した負値として usize に符号化する（`kernel/src/abi/linux/generic/errno.rs:444-453`）。ユーザの観測上は `-errno` 形式である。

### 3.2 Trapframe・タスク文脈などの暗黙前提の分類

| 前提 | 現状の根拠 | 単一アドレス空間・単一アプリ unikernel での扱い |
| --- | --- | --- |
| Trapframe から引数 6 個を読む | `generic/fs.rs:2218,2343`、`generic/time.rs:1136`、`generic/proc.rs:92,101`、`generic/macros.rs:15` | **最小の代替（今回抽出）**: `fs::read_args` / `fs::write_args` / `time::clock_gettime_args` / `proc::request_exit[_group]` を Trapframe 非依存のコアとして切り出し、直接入口は引数をそのまま渡す。トラップ経路は従来どおり `Trapframe` からコアを呼ぶ。 |
| `trapframe.increment_pc_next` で PC を進める | RISC-V `arch/riscv/mod.rs:596`、ハンドラ各所 | **不要（直接経路）**。直接呼び出しには実行した trap 命令がなく PC が存在しない。RISC-V の `increment_pc_next` は `direct_kernel_buffers` 時に即 return するガードを持つ（`arch/riscv/mod.rs:597-602`）。今回の直接コアは元々呼ばない。 |
| `mytask()` が scheduler の per-CPU current task を返す | `task/mod.rs:4416` | **最小の代替**: 起動時に 1 個の leaked `Task` を作り `install_unikernel_current_task` で公開（`task/mod.rs:4388-4408`）。直接コアは `unikernel_task()` で静的ポインタを直接引く（scheduler の per-CPU 探索を避ける）。 |
| per-task ページテーブル経由の user pointer 検証 | `library/std/usercopy.rs:37-105`、`abi/linux/generic/fs.rs:2026-2070` | **最小の代替**: `Task::direct_kernel_buffers` を立て、直接呼び出しではカーネル仮想アドレスをそのままコピーする（`usercopy.rs:49-64,124-141`）。`read_stream_to_user` の事前 translate も同フラグで省略する（`fs.rs:2043-2074`）。NULL・オーバーフロー確認は残す。 |
| fd 表・handle 表 | `generic/mod.rs:122-160,445-455`、`object/handle/mod.rs` | **そのまま残す**: `LinuxAbi` の fd 表（1024 枠）と `Task.handle_table` を使う。標準出力 0/1/2 を early console の `DirectConsoleFile` に向けて初期化する。fd を消すと既存ハンドラの意味が変わるため維持。 |
| ABI 解決・登録 | `abi/mod.rs:684-730`、`generic/mod.rs:4`、`linux/*/mod.rs` の `late_initcall!(register_linux_abi)` | **直接経路では不要**: `direct::init` が `LinuxAbi` を 1 個だけ持ち、PC から ABI を解決しない。通常構成の ABI 登録・トラップ経路は feature 有効時そのまま残す。 |
| Shield / credentials / seccomp | `abi/mod.rs:732`、`generic/credentials.rs`、各ハンドラ | **今回はそのまま残るが直接入口では通らない**: 単一信頼アプリなので `execution_denial` や seccomp は直接入口で評価しない。ハンドラ内の `task.credentials` は bootstrap 権限の初期値のまま。セキュリティ制約が必要なら後で入口に追加する（未対応・判断待ち）。 |
| シグナル配信・再起動可能 syscall | `linux/*/mod.rs` の `deliver_pending_signals` / `deliver_pending_handler`、`generic/signal.rs` | **直接入口では未実装**: 直接入口はシグナル配信、`rt_sigreturn` 相当、EINTR 後の再起動を行わない。`state` に信号状態は bind するが配送ループは呼ばない。 |
| scheduler / 待機・waker | `fs.rs` の `wait_until_ready`/`schedule`、`time.rs:1170` 以降の `Waker`、`fs.rs:2343` の `schedule(trapframe)` | **最小の代替**: 待機フレームを渡せないため `read_args`/`write_args` の `waiting_frame=None` ではブロックせず `EAGAIN`（ログ読みは `ENOSYS`）を返す。`sleep`/`futex` 等は未対応。 |
| タイマー / 割り込み | `generic/time.rs` の POSIX timer、`timer::add_timer`、`KernelTimer` | **直接入口では未使用**: `clock_gettime` は arch カウンタを読む `time::current_time()`（`unikernel` 時は `arch::timer::read_time_ns`）を使う。timer 割り込み・`nanosleep` は未対応。 |
| VFS / ファイル | `generic/fs.rs`、`fs/vfs_v2` | **直接入口では最小**: 0/1/2 の early console ストリームのみ。`openat`/`close`/filesystem 系は未対応で `-ENOSYS`。 |
| errno の返し方 | `generic/errno.rs:444-453` | **そのまま維持**: 直接入口も `-errno` を `isize` で返す。未対応は `-ENOSYS`（`direct.rs:183-186,280-289`）。 |

## 4. 設計判断

### 4.1 直接呼び出し入口の選択肢と採用

| 案 | 利点 | 欠点・最適化の観点 | 判断 |
| --- | --- | --- | --- |
| 既存 `dispatch_common_syscall` を Trapframe 付きで直接呼ぶ | 実装が最小 | 実行時番号の巨大な `match` と全ハンドラが到達可能なまま。番号が定数でも表引きが残る。Trapframe 生成と PC 更新が残る | **不採用（途中版の direct.rs はこれだった。今回置換）** |
| syscall 番号を受ける汎用関数だけを公開 | 任意の libc スタブから呼べる | 番号は実行時値のまま。5 個に絞っても runtime match が残り、番号ごとのインライン化・定数伝播が効かない | **補助（fallback）としてのみ残す**: `syscall` と `scarlet_unikernel_linux_syscall` |
| syscall ごとの型付き入口（Rust 関数 + C ABI シンボル） | 呼び出し先が静的で、番号もディスパッチもない。引数が型付き。呼び出し関係が明確 | 対応 syscall ごとに入口を追加する必要がある | **採用（主経路）** |
| const generic の syscall 入口 `syscall_const::<NR>` | アプリのスタブが `Syscall::Write` 等の定数を渡せば `match` が monomorphize 時に定数畳み込みされ、型付き入口と同じ直接呼び出しになる | 番号が実行時値なら通常の match に戻る | **採用（Rust スタブ向け主経路）** |
| 既存ハンドラを `Trapframe` なしに切り出す | PC 更新・引数展開・Trapframe 確保を除去でき、インライン化のコードが小さい | ハンドラごとにコア抽出が必要 | **採用（今回 read/write/clock_gettime/exit 系で実施）** |

### 4.2 入口の形（実装）

- **Rust 型付き入口**（`kernel/src/unikernel.rs:131-193`、実体 `kernel/src/abi/linux/generic/direct.rs`）:
  - `unikernel::linux::write(fd, &[u8])` / `write_raw(fd, buf, count)`
  - `unikernel::linux::read(fd, &mut [u8])` / `read_raw`
  - `unikernel::linux::clock_gettime(clock_id, &mut [u8; 16])`
  - `unikernel::linux::exit(status)` / `exit_group(status)`（`-> !`、記録後に CPU を停止）
  - `unikernel::linux::syscall_const::<NUMBER>(args)` / `syscall(number, args)`
- **C ABI 入口**（`direct.rs:296-348`）:
  - `scarlet_unikernel_linux_write(fd, buffer, count) -> isize`
  - `scarlet_unikernel_linux_read(fd, buffer, count) -> isize`
  - `scarlet_unikernel_linux_clock_gettime(clock_id, timespec) -> isize`
  - `scarlet_unikernel_linux_exit(status) -> !` / `scarlet_unikernel_linux_exit_group(status) -> !`
  - `scarlet_unikernel_linux_syscall(number, arg0..arg5) -> isize`（実行時番号 fallback）
- 直接入口は `direct::invoke`（`direct.rs:195-204`）で 1 個の `IrqSpinLock<DirectState>` を取得し、`unikernel_task()` の `Task` と `LinuxAbi` を既存コアへ渡す。`Trapframe` は生成しない。
- `kernel/src/unikernel.rs` の既存直接 API（`console_print`/`console_write_str`/`monotonic_time_ns`/`delay_ns`/`halt_forever`、および Native 比較用 `scarlet_unikernel_syscall` 系）はそのまま残した。Linux 直接入口は別モジュール `unikernel::linux` で、`direct::init()` が Linux 用の単一 `Task`・fd 0/1/2・`LinuxAbi` を初期化する。Native の `scarlet_unikernel_syscall` は Linux の fd/handle 表を使わない比較スライスである。

### 4.3 依存方向・循環・feature 共存

- `direct` は `kernel/src/abi/linux/generic/mod.rs:3-4` で `#[cfg(feature = "unikernel")] pub mod direct;` として宣言し、`kernel/src/abi/linux` 自体が `abi-linux` でゲートされる（`abi/mod.rs:23-24`）。したがって `unikernel` 単独（`abi-linux` なし）ではコンパイルされない。
- 依存は `unikernel -> direct -> generic::{fs,time,proc}` の一方向。`generic` の通常コードは `direct` を参照しない（`direct::init` の呼び出しは `unikernel::unikernel_entry` のみ、`unikernel.rs:106-107`）。`direct` が使う `read_args`/`write_args`/`clock_gettime_args`/`request_exit[_group]` は `generic` 内の `pub(crate)` コアで、通常ハンドラもそこを呼ぶ。
- `hosted` と `unikernel` は既存の `compile_error!` で排他（`lib.rs:341-342`）。`network`/`abi-*`/`hypervisor` は unikernel でもコンパイル自体は許し、起動経路から外す設計を維持した（段階的移行のため）。
- 通常構成（`unikernel` なし）では `direct` はコード生成されず、`read_args`/`write_args`/`clock_gettime_args` は従来の Trapframe 経路から呼ばれる。既存の `syscall_table!` と ABI 登録は変更していない。RISC-V の `increment_pc_next` ガード、`time.rs` の unikernel 分岐、`usercopy.rs` のガードはいずれも `#[cfg(feature = "unikernel")]` の内側で、default 構成の挙動は変えない。

### 4.4 fd / handle とエラー表現

- **事実**: 直接入口でも `LinuxAbi` の fd 表（`fd_to_handle` 等）と `Task.handle_table` をそのまま使う。fd 0=ReadOnly、1=WriteOnly、2=WriteOnly を early console の `DirectConsoleFile` へ挿入し、`abi.init_std_fds` で 0..3 を割り当てる（`direct.rs:147-181`）。`DirectConsoleFile` の write は `earlycon::write_bytes`、read は入力バックエンド未実装のため `EIO` を返す。open/close/dup 等は未対応。
- **事実**: エラーは Linux の `-errno`（`isize`）で返す。未対応 syscall は `-ENOSYS`。`read_args`/`write_args` の待機不可ケースは `EAGAIN`、ログ読みは `ENOSYS`。`exit`/`exit_group` は `request_exit[_group]` を呼んだ後、ステータスを `[unikernel] Linux exit_group status N` で出力して `halt_forever()` する（`direct.rs:230-255`）。既存ハンドラには `usize::MAX`（legacy の -1）を返す古い分岐が一部残るため、直接入口はその戻り値をそのまま `isize` として返す（新規の未対応 syscall 判定は `-ENOSYS` 固定）。

## 5. 実装した縦切りと未対応一覧

### 5.1 今回の変更ファイル（主要）

- `kernel/src/abi/linux/generic/direct.rs`（新規）: 単一 Task/LinuxAbi 初期化、early console ストリーム、型付き直接入口、const generic 入口、runtime fallback、C ABI シンボル、最小テスト。
- `kernel/src/abi/linux/generic/mod.rs`: `#[cfg(feature = "unikernel")] pub mod direct;`。
- `kernel/src/abi/linux/generic/fs.rs`: `read_args` / `write_args` の Trapframe 非依存コア抽出（従来ハンドラは `Some(trapframe)` で委譲）、`read_stream_to_user` の direct buffer 対応。
- `kernel/src/abi/linux/generic/time.rs`: `clock_gettime_args` 抽出、`sys_clock_gettime` から委譲。
- `kernel/src/abi/linux/generic/proc.rs`: `request_exit` / `request_exit_group` 抽出、`sys_exit[_group]` から委譲。
- `kernel/src/unikernel.rs`: `unikernel::linux` の型付き API、C ABI re-export、Native スライスの位置づけ文書化。`unikernel_entry` で `direct::init()` を `abi-linux` 時のみ呼ぶ。
- `kernel/src/task/mod.rs`: `direct_kernel_buffers` フラグと `enable/uses_direct_kernel_buffers`、`UNIKERNEL_CURRENT_TASK` と `install_unikernel_current_task`、`unikernel_task()`、`mytask()` の unikernel 分岐、`network`/`abi-linux` 関連の既存 cfg ゲート。
- `kernel/src/library/std/usercopy.rs`: `direct_kernel_buffers` 時の raw kernel address コピー（`copy_from_user`/`copy_to_user`）。
- `kernel/src/earlycon.rs`: `write_bytes`（任意バイト列を early console とログリングへ）。
- `kernel/src/time.rs`: `unikernel` 時に `arch::timer::read_time_ns()` を使う `current_time`/`current_time_ns`（第4段階の延長）。
- `kernel/Cargo.toml`, `kernel/src/lib.rs`, `abi/mod.rs` ほか: 既存の `abi-linux`/`unikernel` feature 構成と起動分岐（前段の変更を維持）。

### 5.2 動作する syscall と未対応

| 区分 | syscall | 直接入口での状態 |
| --- | --- | --- |
| 対応 | `read` (0) | `fs::read_args(..., None)`。fd 0 は入力バックエンド未実装で `-EIO`。他 fd はハンドラの判定に従う |
| 対応 | `write` (1) | `fs::write_args(..., None)`。fd 1/2 は `earlycon::write_bytes` へ出力、`-errno`/書き込みバイト数を返す |
| 対応 | `clock_gettime` (113) | `time::clock_gettime_args(task, clock_id, timespec)`。wall clock 未 seed 時は REALTIME が monotonic fallback。`clock_id` 不正は `-EINVAL`、NULL/範囲不正は `-EFAULT` |
| 対応 | `exit` (93), `exit_group` (94) | `proc::request_exit[_group]` を記録し、ログ出力後 `halt_forever()`。scheduler の exit 処理は走らない |
| 未対応 | 上記以外の全 Linux syscall（`openat`, `close`, `lseek`, `ioctl`, `dup`, `fcntl`, `mmap`, `munmap`, `brk`, `clone`, `fork`, `execve`, `wait4`, `rt_sigaction`, `rt_sigprocmask`, `kill`, `futex`, `nanosleep`/`clock_nanosleep`, `timer*`, socket 系, `getpid` 等） | `-ENOSYS` を返す。理由は下記 |

**未対応の理由（事実と設計上の理由）**

- **プロセス/スレッド/exec/fork/clone/exit の完全処理**: `clone`/`fork`/`execve` は scheduler、`Task::clone_task`、ELF ローダ、VFS、`TransparentExecutor`、`process_deferred_exit_request` を必要とする（`abi/mod.rs:684-730`、`task/mod.rs:2793-2865`、`elf_loader/mod.rs`）。単一アプリ unikernel には別タスクが存在しないため、今回の範囲外。`exit` はプロセス終了と割り切って halt する。
- **シグナル/再起動可能 syscall**: `deliver_pending_signals`、`deliver_pending_handler`、`rt_sigreturn`、ユーザハンドラ trampoline が必要（`linux/*/mod.rs:127-139`、`linux/aarch64/signal.rs`、`linux/riscv64/signal.rs`）。Trapframe とユーザ復帰経路が前提で、直接 EL1 実行の単一アプリでは配送先がない。
- **mmap/mprotect/brk/mremap**: per-task `VirtualMemoryManager` のページテーブル・ページフォールト・ファイル backed mapping・`user_vm_init` が前提（`task/mod.rs:1272-1296`、`generic/mm.rs`）。直接アプリは起動時の boot ページテーブル/direct map 上で動くため、動的メモリ管理は未実装。
- **VFS/file descriptor 系**: `openat` 等は VFS マネージャ、mount namespace、Shield のファイル権限、`VfsManager` を必要とする。直接入口は fd 0/1/2 の early console だけを提供する。
- **socket/ipc/network**: `network` feature を無効にした unikernel 構成では `socket_disabled.rs` も含め socket syscall は `ENOSYS`。有効にしても `Task.network`、network domain、scheduler 待機が必要で、直接入口では配線していない。
- **ブロッキング待機（nanosleep, futex, poll/select, blocking read/write）**: `Waker::wait_with_timeout_owned(..., trapframe, ...)` や `selectable.wait_until_ready(..., trapframe, ...)` が保存 Trapframe と scheduler を要求する（`time.rs:1170-1250`、`fs.rs:2145-2215`）。待機フレームを渡さない直接コアは `EAGAIN`/`ENOSYS` を返す。
- **タイマー/割り込み**: `KernelTimer`、`InterruptManager`、`add_timer` は driver/早期 initcall と割り込みコントローラ初期化に依存するため、現行 unikernel 起動では使わない（`UNIKERNEL_PHASE2.md` 7章）。`clock_gettime` は arch カウンタ読み出しのみ。
- **fd 0 の入力**: early console は出力専用で、UART 入力ドライバ/TTY を初期化していない。`DirectConsoleFile::read` は `EIO` を返す。

## 6. 呼び出し関係に基づく最適化

### 6.1 到達可能性の根の棚卸し（事実とコード根拠）

- **initcall 登録**: `early_initcall!`/`driver_initcall!`/`late_initcall!` は `#[used]` の `static fn()` をリンカセクションへ置く（`kernel/src/initcall/early.rs:5-22`、`driver.rs:30-49`、`late.rs:2-18`）。ソース上の `initcall!` 出現は 58 箇所。RISC-V の unikernel + `abi-linux` 構成のオブジェクトでは実際に 37 個の `__*INITCALL__` シンボルが存在した（AArch64 専用コードを除くため）。リンカスクリプトは `.initcall` を `.rodata` に出力し、`__INITCALL_*` 境界を定義する（`projects/aarch64-limine-microvm/bsp/lds/aarch64_limine.ld:48-59`、`kernel/lds/riscv64_limine.ld:43-54`）。
- **syscall dispatch 表**: `abi/linux/generic/mod.rs:630-642` の `dispatch_common_syscall` -> `dispatch_standard_common_syscall` が全 Linux syscall ハンドラを 1 個の `match` に展開し、全ハンドラとその依存を参照する（`macros.rs:4-21`）。Linux ABI の登録 `late_initcall!(register_linux_abi)`（`abi/linux/aarch64/mod.rs:465`、`riscv64/mod.rs:404`）は `LinuxAarch64Abi` / `LinuxRiscv64Abi` の trait object（`AbiModule::handle_syscall` を含む vtable）を登録するため、initcall を残す限りこの dispatch 表とハンドラ群が到達可能になる。
- **ABI / ドライバ / FS レジストリ**: `AbiRegistry`、`DeviceManager`、`FS_DRIVER_MANAGER`、`VFS`、`NetworkManager` はグローバルシングルトンで、通常起動の `start_prepared_kernel` から直列に参照される（`lib.rs:892-1137`）。unikernel 分岐では `start_prepared_kernel` を呼ばないが、モジュール自体は feature で切らない限りコンパイルされ、initcall の `#[used]` が残る。
- **dyn trait / 関数ポインタ**: `Task.handle_table` は `KernelObject::File(Arc<dyn FileObject>)` 等を保持し、`object.as_stream()` / `as_selectable()` は trait object 経由の動的呼び出し（`object/handle/mod.rs`、`object/capability/stream.rs`）。`read_args`/`write_args` は `StreamOps` vtable を呼ぶため、コンクリート型（`DirectConsoleFile`）への devirtualize は通常の Rust 最適化では起きにくい。
- **linker / boot の `#[used]`**: Limine リクエスト（`kernel/src/boot/limine.rs:18-62`）、FDT リクエスト（`arch/riscv/boot/limine.rs:24-28`）、LSM シンボル（`lsm/symbol.rs:167`）も `#[used]` でルートになる。
- **過去の 2026-12-13 測定との関係**: 過去記録（initcall の `#[used]` ルートが約 2.60MB、ルート除去で leaf が text 9,542B）は、この worktree のログ/スクリプトとしては再現手順が残っていない。今回の環境では同じ測定条件（全 initcall を外した最小リンク）を再現していないため、2.60MB / 9,542B は過去値として引用し、今回の数値とは混同しない。

### 6.2 直接呼び出し経路の最適化可能性

- **事実（番号の消去）**: 型付き入口 `direct::write` 等は `dispatch_standard_common_syscall` を参照せず、`fs::write_args` 等の具体コアへ直接呼び出す。最終オブジェクトの `direct::write` のリロケーション/呼び出し先は `scarlet::abi::linux::generic::fs::write_args` で、`dispatch_standard_common_syscall` への参照はない（6.4 の測定参照）。`syscall_const<const NUMBER>` は `match NUMBER` なので monomorphize 時に定数畳み込みされ、`syscall_const::<64>` は `direct::write` と同じ経路になる。`#[inline]` により `unikernel::linux::write` 等の薄い wrapper は crate 境界を越えて MIR インライン可能（Rust の `#[inline]` は LTO なしでも下流 crate に MIR を公開する）。
- **事実（Trapframe の除去）**: `read_args`/`write_args`/`clock_gettime_args`/`request_exit[_group]` は Trapframe を引数に取らず、直接入口は `Trapframe::new()` を行わない。これにより引数展開・`increment_pc_next`・Trapframe のゼロ初期化・`trapframe` 経由の分岐が直接経路から除かれる。
- **残る最適化阻害（効かない箇所）**:
  1. `read_args`/`write_args` は `StreamOps`/`Selectable` の trait object 呼び出しを含む（`DirectConsoleFile` を直接型として呼ぶ専用 fast path にしない限り virtual call は残る）。
  2. ハンドラコア本体（`write_args` 908 B、`read_args` 5,592 B）は `#[inline]` 指定がなく、`direct` と同一 crate 内ではあるが、アプリ crate からカーネル crate をまたぐ完全インライン化には LTO（またはハンドラへの `#[inline]` 付与）が必要。特にアプリとカーネルを別 crate/別コンパイル単位にする場合、`#[inline]` のないコアは関数呼び出しとして残る。
  3. `direct::invoke` は `Once` の `STATE.get()`、`IrqSpinLock::lock()`（割り込み禁止・preempt guard）、`unikernel_task()` の AtomicPtr load を毎回行う。単一スレッド unikernel ならロック/Once を初期化後 static mut 相当に落とす余地がある（安全性・割り込み併用の設計判断が必要）。
  4. `#[cfg(feature = "unikernel")]` でも既存の `#[used]` initcall と Linux ABI 登録は残り、`register_linux_abi` -> `dispatch_common_syscall` 経由で全 Linux syscall ハンドラがリンク対象に残りうる。`unikernel` の起動経路が呼ばないことと、リンカが実際に落とすことは別問題である（6.4 の計測を参照）。unikernel 用に initcall 登録を明示的に無効化/除外する feature 設計が必要（提案）。
  5. `KernelObject` の中央 enum や `Arc<dyn ...>`、`Task` は動的確保とデストラクタ/ドロップ経路を引き込む。`DirectState` は `LinuxAbi`（fd 表の Vec 等）を heap に持つため、ゼロ初期化 DCE では消えない。
  6. アプリ側が既存の C libc/ld.so をそのまま使う場合、libc の syscall ラッパーと PLT/動的解決の境界で最適化が切れ、番号も実行時値のままになる。直接リンクの効果を得るには shim 経由で型付き入口/C シンボルを直接呼ぶ必要がある。

### 6.3 ビルド設定の現状と提案

**現状（事実）**

- `kernel/.cargo/config.toml:1-5`（および BSP の `.cargo/config.toml`）に `[profile.dev] opt-level = 3` / `[profile.test] opt-level = 3`。`cargo check` の rustc コマンドラインでも `-C opt-level=3 -C debug-assertions=on -C debuginfo=2 -C embed-bitcode=no` を確認した。
- `kernel/Cargo.toml` に `[profile.release]`/`lto`/`codegen-units` 設定はない（既定の dev/release プロファイル）。BSP の `Cargo.toml` にも明示プロファイルはない。リポジトリ直下の `.cargo/Cargo.toml:16-20` には user workspace 用の `panic = "abort"` があるが、`kernel` ディレクトリからのビルドには適用されない。
- ターゲット JSON（`kernel/targets/riscv64gc-unknown-none-elf.json`、`aarch64-unknown-none-elf.json`）は `panic-strategy: abort`、`relocation-model: static`、リンカは rust-lld。`.cargo/config.toml` の rustflags に `--gc-sections` の明示はない（rustc/lld の既定に委ねている）。
- モジュールは単一 crate 内で feature ゲートされており、`#[used]` initcall は feature を切らない限りモジュールとともに残る。

**提案（unikernel 用 BSP/アプリのビルド設定例）**

```toml
[profile.release]
opt-level = 3
lto = "fat"
codegen-units = 1
panic = "abort"
# デバッグビルドとは別に、イメージ計測時のみ strip = "symbols" を検討
# strip = "symbols"
```

- アプリとカーネルを同一 Cargo build/profile の path 依存（rlib）としてビルドし、`lto = "fat"` + `codegen-units = 1` を BSP の profile に置くことで、Rust の crate 境界を越えたインライン化・定数伝播・DCE が効く。`staticlib`/独立ビルドの C オブジェクトや musl/glibc の .so は LTO 単位に入らない。
- `--gc-sections` を有効にする場合はリンカスクリプトの `KEEP` と `#[used]` の相互作用を確認する。unikernel では `#[cfg(not(feature = "unikernel"))]` を initcall マクロ周辺に付けるか、明示的な初期化リストへ移行し、ABI 登録 initcall も `unikernel` では登録しない feature 設計が望ましい（現状は登録自体は残る）。
- アプリが C の shim を使う場合、shim も `clang -O3 -flto` 等で LTO し、最終リンクに LLVM LTO を通す。そうでなくても C shim から `scarlet_unikernel_linux_write` 等の C シンボルへ直接呼ぶことで、番号・ディスパッチ表の除去は維持できる。
- `build-std` の core/compiler_builtins/alloc は Cargo 経由でビルドされるため LTO 対象に含められる構成が望ましい。ただし本環境では LTO 設定を適用した実リンク・計測は実施していない（後述）。

### 6.4 測定結果と再現コマンド

**測定環境と条件**: `/home/hatch/.cargo/bin/rustc 1.94.0-nightly (0e8999942 2025-12-30)`、`cargo` 同 nightly、host Linux x86_64、target `kernel/targets/riscv64gc-unknown-none-elf.json`、`profile.dev`（`opt-level=3`、debug assertions 有効、debuginfo あり、既定の codegen-units、LTO なし）。オブジェクトは次のコマンドで生成し、`readelf -SW` のセクションサイズ合計、`nm --defined-only`、`llvm-objdump-23`、ELF リロケーションの直接解析で確認した。

```sh
# kernel ディレクトリで実行
cargo rustc --lib --locked --no-default-features \
  --features "user-fpu,user-vector,limine,unikernel,abi-linux" -- --emit=obj
cargo rustc --lib --locked -- --emit=obj   # default 構成
```

**オブジェクト計測結果（riscv64）**

| 構成 | `.text*` 合計 | `.rodata*`/`.initcall*` 合計 | `.data*` 合計 | `.bss*` 合計 | 定義シンボル数 | initcall 登録シンボル |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `unikernel` + `abi-linux`（`network`/`hypervisor`/他 ABI 無効） | 4,560,618 B | 451,750 B | 8,397,024 B | 713,033 B | 1,572,024 | 37 |
| `default`（全 feature） | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 | 未測定 |

- **事実（直接経路の記号とサイズ）**: `unikernel + abi-linux` オブジェクトでは、`scarlet_unikernel_linux_write` は 200 B で、リロケーション先は `scarlet::abi::linux::generic::fs::write_args`（`direct::write` は `#[inline]` のため wrapper にインライン化され、独立シンボルを残さない）。`scarlet_unikernel_linux_read` も 200 B で `fs::read_args` へ、`scarlet_unikernel_linux_clock_gettime` は 190 B で `time::clock_gettime_args` へ直接リロケーションする。`dispatch_standard_common_syscall`、`dispatch_common_syscall`、`syscall_table` のどれもこの 3 つの呼び出しグラフには現れない。`scarlet_unikernel_linux_syscall`（実行時番号 fallback）は 32 B で `direct::syscall`（494 B）へ呼び、その中に 5 syscall の小さい runtime match がある。`direct::syscall_const` はオブジェクト内で未使用のためインスタンス化されない（後述の probe アプリで確認）。
- **事実（ハンドラコアのサイズ）**: `fs::write_args` 908 B、`fs::read_args` 5,592 B、`time::clock_gettime_args` 456 B、`proc::request_exit_group` 102 B、`dispatch_standard_common_syscall` 2,216 B。直接入口はハンドラコアだけを呼ぶが、既存のトラップ経路と initcall 登録が残るため dispatch 表と全ハンドラは同じオブジェクト内に併存している。
- **事実（initcall）**: `unikernel + abi-linux` のオブジェクトに `.initcall.driver`/`.initcall.late` の入力セクションが 37 個あり、`__*INITCALL__` シンボルも 37 個。`register_linux_abi` の `late_initcall!` と各ドライバ/FS/device の登録が残っている（`unikernel` feature は起動時に呼ばないだけで登録を除去していない）。
- **過去値との比較**: 2026-12-13 の「initcall `#[used]` ルート約 2.60MB、ルート除去で leaf text 9,542 B」は、この環境に測定スクリプト・条件が残っておらず再現していない。今回のオブジェクトは `--emit=obj` の再配置可能オブジェクトであり、リンク後 GC 前の値であるため、過去値と直接比較しない。

**default 構成のオブジェクト計測について**: 同じコマンドを `timeout 900 cargo rustc --lib --locked -- --emit=obj` で実行したが、900 秒でタイムアウト（EXIT=124）し、完了しなかった。default 構成のオブジェクトサイズ・到達シンボル数は今回未測定である。一部の機能だけを無効にした構成との差を数値で出すには、CI 等で十分な時間を確保して再実行する必要がある。

**カスタム probe アプリの実リンク試行**: `/tmp/opencode/unikernel-probe` に最小の probe BSP（`arch_start_kernel` が `scarlet::arch::riscv::boot::limine::limine_entry()` を呼び、`scarlet_unikernel_main` が `syscall_const::<1>` で write して `exit_group(0)` する no_std アプリ）を作り、`CARGO_TARGET_DIR=kernel/target cargo build --offline` を 120 秒で試したが、依存の再コンパイルが終わらずタイムアウト（EXIT=124）した。実リンク後の `.text` と `syscall_const` の畳み込み確認は未完了である（probe crate はリポジトリ外の一時ファイルで、worktree には追加していない）。

**数値で示せないもの**: この環境には `cargo-scarlet` と `nix` がなく、プロジェクト BSP / Limine イメージの正規ビルドと QEMU 実行ができない。最終イメージの `.text` サイズ、起動時間、実行時メモリは未測定。オブジェクトサイズは関数セクションを含む再配置可能オブジェクトであり、リンク後 GC の結果ではない。default 構成のオブジェクト計測も上記のとおりタイムアウトした。

## 7. 検証コマンドと結果

環境: `/home/hatch/.cargo/bin/cargo` / `rustc 1.94.0-nightly (0e8999942 2025-12-30)`。すべて `kernel` ディレクトリで `--locked` 付き、`cargo check` は dev プロファイル（`opt-level=3`）で実行した。QEMU・実機は未実行。

| 構成 | コマンド（`cargo check --locked` に続くもの） | 結果 |
| --- | --- | --- |
| 通常 riscv64 lib | なし | 成功（Finished、エラー 0） |
| 通常 riscv64 tests | `--tests` | 成功 |
| 通常 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json` | 成功 |
| 通常 aarch64 tests | `--target targets/aarch64-unknown-none-elf.json --tests` | 成功 |
| unikernel + abi-linux riscv64 lib | `--no-default-features --features "user-fpu,user-vector,limine,unikernel,abi-linux"` | 成功 |
| unikernel + abi-linux riscv64 tests | 上記 + `--tests` | 成功（20.13s） |
| unikernel + abi-linux aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,limine,unikernel,abi-linux"` | 成功（18.26s） |
| unikernel + abi-linux aarch64 tests | 上記 + `--tests` | 成功（11.68s） |
| unikernel のみ（abi-linux なし）riscv64 lib | `--no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功（10.06s） |
| unikernel のみ（abi-linux なし）riscv64 tests | 上記 + `--tests` | 成功（21.17s） |
| unikernel のみ（abi-linux なし）aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功（8.22s） |
| unikernel のみ（abi-linux なし）aarch64 tests | 上記 + `--tests` | 成功（15.48s） |

その他の確認:

- `cargo rustc --lib --locked --no-default-features --features "user-fpu,user-vector,limine,unikernel,abi-linux" -- --emit=obj`: 成功（4分38秒、exit 0）。生成オブジェクト 238 MiB。セクション合計とシンボル数を 6.4 に記録した。
- `cargo rustc --lib --locked -- --emit=obj`（default）: 900 秒タイムアウト（EXIT=124、未完了）。
- `git diff --check`: 成功（空白エラーなし）。
- `python3 -m py_compile tools/test-network-management.py tools/test-network-perf.py`: 成功。
- `cargo fmt -- --check` / `rustfmt`: 実行不可。環境の nightly-2025-12-31 ツールチェーンに `rustfmt` コンポーネントが入っておらず、`error: 'cargo-fmt' is not installed for the toolchain 'nightly-2025-12-31-x86_64-unknown-linux-gnu'` となる（前段と同じ）。追加コードは既存の整形に手動で合わせた。
- 実リンク・QEMU: 未実施。この環境には `qemu-system-aarch64` / `qemu-system-riscv64`、`nix`、`cargo-scarlet` が無い。カスタム probe の実リンクも 120 秒タイムアウトで未完了（6.4）。したがって `scarlet_unikernel_main` のリンク解決、`syscall_const::<1>` のリンク後コード生成、実機での write/clock_gettime/exit_group 動作は未検証である。

## 8. 残課題と判断待ち

### 8.1 残課題

1. **実 BSP / 最小アプリの追加**: `projects/aarch64-limine-unikernel` 等の BSP と、`unikernel::linux::write`/`clock_gettime`/`exit_group` を呼ぶ no_std アプリを追加し、`cargo scarlet build` と QEMU で起動・出力・終了を確認する。現状はカーネルライブラリの `cargo check` までで、`scarlet_unikernel_main` の実リンクは未確認。
2. **アプリ側シムと C ABI の契約**: `scarlet_unikernel_linux_*` を呼ぶ最小 shim（`_start`, `write`, `read`, `clock_gettime`, `exit`）をリポジトリ内に置くか、外部アプリ側に置くかを決める。既存 libc を改変する案との比較も必要。
3. **initcall の unikernel 除外**: `unikernel` 時に ABI 登録・ドライバ登録 initcall をコンパイル対象から外す、または明示初期化リストへ置き換える。これにより `dispatch_common_syscall` や不要ドライバがリンクから落ちるかを実測する。
4. **直接入口の対応 syscall 拡張**: まず `close`, `getpid`, `getuid/getgid` 等の非ブロッキング単純 syscall、次に `openat`/`read`/`write` のファイル API（VFS を残すか、埋め込み RO FS かを決める）、`mmap`/`brk`（単一アドレス空間のアロケータとページテーブル）、`nanosleep`/タイマー。
5. **シグナル/待機/Shield の直接入口方針**: 単一信頼アプリで Shield/seccomp を無効とするか、簡易な権限チェックを入口に残すか。`waiting_frame=None` の `EAGAIN` を unikernel で許容するか、非ブロッキングの契約にするか。
6. **計測の自動化**: `--emit=obj` / リンク後 ELF の `.text`/`.initcall.*`/到達シンボル数を CI で比較するスクリプト化。過去の 2026-12-13 測定条件（initcall 除去時の 2.60MB / 9,542B）を再現する手順の文書化。
7. **Native 比較スライス**: `scarlet_unikernel_syscall` は最小の比較用に留めた。`scarlet-sys` に `unikernel` feature を入れて直接リンクするかは未決。`user/lib/std`（scarlet-std）はレガシーのため対象外のまま。

### 8.2 判断待ち

- **libc の扱い**: 独自最小 shim を新設するか、musl/glibc を patched libc として保守するか、static musl アプリをビルドして `syscall` 相当だけリンク差し替えするか。外部ツールチェーンをどこまでリポジトリに取り込むか。
- **既存 Linux バイナリの互換範囲**: 動的リンク済みの Debian/Buildroot バイナリを unikernel で動かす必要があるか。必要なら ELF ローダ/VFS/mmap/dynamic linker/vDSO を unikernel に含める設計が別途必要。
- **`unikernel` と `abi-linux` の feature 関係**: `unikernel` 単独では Linux 直接入口はコンパイルされない現状（`abi-linux` 必須）。`unikernel` を選択したら `abi-linux` を自動有効にするか、`unikernel-linux` のような複合 feature にするか。
- **Shield/credentials の要否**: 単一アプリ unikernel で `execution_denial`/seccomp を入口で評価しない現状を正式な仕様とするか、簡易チェックを追加するか。
- **`read` fd 0 の扱い**: early console 入力（UART ポーリング/割り込み）を追加するか、fd 0 は明示的に `EIO` のままとするか。
- **`exit` の終了通知**: 現在はログ出力後 `halt_forever()`。QEMU/プラットフォームへ終了コードを返す仕組み（セミホスティング等）を追加するか。
- **`scarlet-std`（`user/lib/std`）の互換要否**: レガシーとして対象外にした。将来 unikernel でサポートするかは判断待ち。

## 9. 追撃フェーズ（2026-12-16 続き）: initcall除外、マクロ一括生成、関数ごとshim、DCE実証

本章は第6〜8章の後続作業の記録である。第6.4章の数値は変更前の状態、第9.3章の数値は本段階の変更後であり、条件を明記して比較する。コミット・pushはしていない。新規変更は `kernel/src/initcall/{early,driver,late}.rs`、`kernel/src/abi/linux/generic/{macros.rs,mod.rs,direct.rs}`、`kernel/src/arch/{riscv,aarch64}/trap/exception.rs`、`kernel/src/task/mod.rs`、`kernel/src/unikernel.rs`、新規 `user/lib/scarlet-unikernel-shim/` である。

### 9.1 initcall登録のunikernel時除外と残存ルートの特定

**事実（実装）**

- `kernel/src/initcall/{early,driver,late}.rs` の `early_initcall!` / `driver_initcall!` / `late_initcall!` が生成する `#[used] static` を `#[cfg(not(feature = "unikernel"))]` で囲んだ。通常構成では従来どおり `.initcall.early` / `.initcall.driver` / `.initcall.late` に登録される。`unikernel` 構成では37個の登録静的オブジェクト（`register_linux_abi`、ドライバ、FS、device登録など）がそもそも生成されない。
- `unikernel` の起動経路は元々 initcall 実行関数（`early_initcall_call` / `driver_initcall_call` / `call_initcalls`）を呼んでいずれも呼んでいない。必要な初期化は `start_kernel` の共通処理（`earlyfb::configure`、boot CPU登録、`prepare_bare_metal_memory`）と `unikernel_entry` からの明示呼び出し `abi::linux::generic::direct::init()` のみで、initcall に移す必要があるものはなかった。したがって残した初期化は「なし」であり、明示初期化リストは既存の `direct::init()` のままである。
- initcall除外後も実リンクの `.text` は約1.93MB残った。リンクマップとシンボルから、ルートは主に次の2つと特定した（事実）。
  1. `limine_entry` -> `arch::riscv::boot::init_cpu` -> `trap_init` がカーネルトラップベクタ `_kernel_trap_entry` と `arch_kernel_trap_handler` を登録し、`arch_exception_handler` の `ECALL_FROM_U_MODE` / `SvcAarch64` 分岐が `abi::syscall_dispatcher` を参照していた。`syscall_dispatcher` は `Task::with_default_abi_mut` 経由で ABI trait object を呼び、Linux/native のトラップ用syscall表全体を引き込んでいた。
  2. `Task::new_with_namespace` が `default_abi: Some(Box::new(ScarletAbi::default()))` を生成していた。`ScarletAbi` の vtable が `handle_syscall` 経由で native syscall 表（`syscall_handler_number`）を参照し、executor/VFS/scheduler まで到達可能にしていた。
- 対処（事実）:
  - `kernel/src/arch/riscv/trap/exception.rs` と `kernel/src/arch/aarch64/trap/exception.rs` で、`syscall_dispatcher` の import と ECALL/SVC のsyscall処理アームを `#[cfg(not(feature = "unikernel"))]` にした。unikernel側の同アームは panic して直接入口の利用を促す（直接入口はトラップ命令を発行しない）。通常構成のトラップ経路は元のコードのまま。
  - `kernel/src/task/mod.rs` で `ScarletAbi` import と `Task::new_with_namespace` の `default_abi` 初期化を `#[cfg(not(feature = "unikernel"))]` と `#[cfg(feature = "unikernel")]` に分け、unikernel では `TaskLocal::new(None)` にした。unikernel の直接入口は `LinuxAbi` を `direct::STATE` に持ち、Task の `default_abi` を使わない。
- これにより実リンク（9.3）で `register_linux_abi`、`dispatch_standard_common_syscall`、`dispatch_common_syscall`、`syscall_dispatcher`、`syscall_handler_number`、`fs::sys_*` / `clock_gettime_args` の未使用分などがリンクから消え、`nm` で initcall 登録シンボル0件、`.initcall` セクション0 B、`scarlet::executor::` 0件になった。

**残るルート（事実と推測）**

- 事実: それでも typed probe の `.text` は702,176 Bある。残る主なシンボル群は `scarlet::sched::` 159件、`scarlet::object::` 202件、`scarlet::device::` 系のdrop/glue 225件、`scarlet::vm::` 66件、`scarlet::task::` 44件、`scarlet::fs::vfs_v2::` 39件、`scarlet::abi::linux::generic::` 37件だった。
- 推測（コード根拠あり、個別のリンク切断実験は未実施）: 残存の主因は (a) `limine_entry` -> `init_cpu` -> `trap_init` が依然として `_kernel_trap_entry` と `arch_kernel_trap_handler` を登録するため、例外ハンドラ（ページフォルト処理、`current_task`、`schedule`、`VirtualMemoryManager`）が残る、(b) `Task::new_with_namespace` が `VirtualMemoryManager::new_kernel()`、`MountNamespace::new()`、`HandleTable::new()`、`Credentials::bootstrap()` 等を構築するため、それらの型のdrop/glueと関連メソッドが残る、(c) `.limine_requests` 648 B は `KEEP` と `#[used]` で必須。initcall 由来のルートは0件である。
- 追加削減するなら unikernel 専用の最小例外/フォールトハンドラと `Task` から VM manager 等を外す構造分離が必要で、今回の範囲では行っていない（9.8 参照）。

### 9.2 マクロによるsyscall定義表の一括生成

**実装の形（事実）**

- `kernel/src/abi/linux/generic/macros.rs` の `syscall_table!` に任意の `; direct { ... }` 節を追加した。既存のトラップ表（`Syscall` enum と `dispatch_standard_common_syscall`）と同じマクロ呼び出し・同じ表に direct メタデータを置き、direct 側の番号は `Syscall::<Variant> as usize` から取得する。番号を二重に書かないため、トラップ経路と直接経路の番号は乖離しない。direct 節に存在しない variant を書けばコンパイルエラーになる。
- 1つの direct 項目から `#[cfg(feature = "unikernel")]` の `direct_generated` モジュール内に次を生成する:
  - 型付きRust入口 `pub fn read/write/clock_gettime/exit/exit_group(...)`
  - `#[unsafe(no_mangle)] pub unsafe extern "C" fn scarlet_unikernel_linux_<name>(...)`
  - `syscall_const::<NUMBER>(args)` のconst generic matchアーム（`Syscall::Variant as usize` の定数パターン）
  - `syscall(number, args)` の実行時番号matchアーム
- 定義表は `kernel/src/abi/linux/generic/mod.rs` の既存 `syscall_table!` 呼び出し1箇所に統合した。direct 対応は `Read` / `Write` / `ClockGettime` / `Exit` / `ExitGroup` の5件で、それぞれ `fs::read_args` / `fs::write_args` / `time::clock_gettime_args` / `proc::request_exit[_group]` のTrapframe非依存コアを呼ぶ。トラップ側ハンドラ（`fs::sys_read` 等）は従来どおり `Some(trapframe)` を渡して同じコアを呼ぶ。
- 手書きの `kernel/src/abi/linux/generic/direct.rs` の型付き入口・Cシンボル・`syscall_const`・`syscall` は削除し、`direct_generated` からの re-export に置き換えた。手書きに残したのは `DirectConsoleFile`、`STATE`/`init`、`invoke`、`exit_with`/`exit_with_group`、汎用番号fallbackのCラッパ `scarlet_unikernel_linux_syscall`、エラー・テストである。`READ_NUMBER` 等の定数も `Syscall` variant からの導出に変更した。`clock_gettime` の型付き入口は `i32`（Linux `clockid_t`）を取るように揃えた。
- トラップ表に載っているが direct 節にないsyscall（`openat`, `mmap`, socket 等）は直接入口を持たず `-ENOSYS` になる。トラップ側の表と実装は変更していない。

**Unikraft方式との対応（出典付き）**

- 出典: <https://unikraft.org/docs/internals/syscall-shim> と <https://unikraft.org/blog/2022-12-02-unikraft-releases-janus>。Unikraft は `UK_SYSCALL_DEFINE` / `UK_SYSCALL_R_DEFINE` マクロで1つのsyscall定義から `uk_syscall_e_<name>`（errno形式）、`uk_syscall_r_<name>`（raw、-errno形式）、`<name>`（型付きlibcラッパ）の3シンボルを生成し、`Makefile.uk` の `UK_PROVIDED_SYSCALLS-y += write-3` のような登録から番号->ハンドラのsyscall shim表を生成する。同表はバイナリ互換や実行時 `syscall()` 用のfallbackである。musl統合では syscall_shim のマクロがmusl内のsyscall呼び出しをコンパイル時に直接関数呼び出しへ置換し、本命経路は番号を経由しない。「Drop unused functions and data」ビルドオプションで未使用variantを落とす。
- Scarletで採用した部分: (1) 1つのsyscall定義表から型付き入口とCシンボルを一括生成する、(2) 同じ表から番号fallback（const generic と実行時match）も生成して乖離を防ぐ、(3) 関数ごとshimをCシンボルへ直接結線する、(4) `--gc-sections` と関数セクションで未使用ハンドラを落とす。これは上記Unikraftの設計を参考にした既存方式の適用であり、新規の独自発明ではない。
- 採用しなかった部分と理由: Unikraft の `Makefile.uk` からの表生成やmuslソース内の呼び出し置換は、このリポジトリに musl/glibc のソースとツールチェーン改変機構がないため行っていない（9.4の境界）。`uk_syscall_e_` / `uk_syscall_r_` の2系統error表現も今回のCシンボルはLinuxの `-errno` 1系統に留め、errno変換は最小shim側で行う。番号fallbackは互換用に残し、関数ごとshimを本命とする。

### 9.3 関数ごとlibc shim

**事実（実装）**

- 新規クレート `user/lib/scarlet-unikernel-shim`（`#![no_std]`、外部依存なし）を追加した。C ABIシンボル `read` / `write` / `clock_gettime` / `_exit` / `exit` / `exit_group` と `__errno_location` を提供し、それぞれが `scarlet_unikernel_linux_read` / `_write` / `_clock_gettime` / `_exit_group` を直接呼ぶ。`__syscall(number, ...)` や `scarlet_unikernel_linux_syscall` は参照しない。
- shim は単一スレッド前提の最小実装で、`errno` はグローバル1枠（`__errno_location` 経由）、`exit`/`exit_group` は `_exit` 相当（atexit/stdioフラッシュなし）、`_start` やスタック初期化、allocator、stdio buffering は含まない。関数ごとのシンボルは独立した `.text.*` セクションに置かれ、`--gc-sections` で未使用の shim 関数とその参照先を落とせる（probe の typed ビルドでは `write`/`_exit`/`exit`/`exit_group` のみ残った）。
- 結線できる範囲: 静的リンクする unikernel アプリ（C shim または no_std Rust アプリ）が上記関数を呼ぶ構成。未改変の単一 `__syscall` スタブしか持たない外部libcをそのまま使う場合は `scarlet_unikernel_linux_syscall` が受ける。既存の動的 libc（musl/glibc/bionic）の hidden syscall スタブをシンボル差し替えだけで置換することはできず、libcソース/ツールチェーンの改変が必要である（今回の範囲外・境界）。
- 位置づけの文書化: `direct.rs` の docコメント、`kernel/src/unikernel.rs` の `scarlet_unikernel_syscall[_u64]` docコメント、本章で、番号形式のfallbackは「未改変の単一syscallスタブ用（Native側はレガシー `scarlet-std`/`scarlet-sys` facade用）」であり、本命は型付き入口＋関数ごとshimであることを明記した。const generic の `syscall_const` は定数番号をコンパイル時に畳み込むため、Rust側の型付きRust入口に近い位置づけである。

### 9.4 実リンクでのサイズ・到達シンボル測定とDCE実証

**測定条件（すべて同一）**

- 環境: `/home/hatch/.cargo/bin/rustc 1.94.0-nightly (0e8999942 2025-12-30)`、host Linux x86_64、target `kernel/targets/riscv64gc-unknown-none-elf.json`。
- Probe BSP/アプリ: `/tmp/opencode/unikernel-probe`（リポジトリ外、`arch_start_kernel` が `scarlet::arch::riscv::boot::limine::limine_entry()` を呼び、`scarlet_unikernel_main` が動作する最小アプリ）。`scarlet` を `default-features = false, features = ["user-fpu","user-vector","limine","unikernel","abi-linux"]` でpath依存。typed は shim の `write(1, msg, len)` と `exit_group(0)` を呼び、fallback は `scarlet_unikernel_linux_syscall(64, 1, msg, len, 0, 0, 0)` と 型付き `exit_group` を呼ぶ。
- Profile: `dev`（`opt-level=3`, `debug=0`, `incremental=false`）。LTOなし、既定codegen-units。リンカは target の `rust-lld`、リンカスクリプト `kernel/lds/riscv64_limine.ld`。リンク時 `-C link-arg=--gc-sections` を指定（rustc自体も `--gc-sections` を渡す）。コマンドは `/tmp/opencode/unikernel-probe` で `CARGO_TARGET_DIR=<worktree>/kernel/target cargo build --offline --bin typed --bin fallback`。

**実リンク結果（riscv64、`readelf`/`size -A`/`nm`）**

| 構成 / 時点 | `.text` | `.rodata` | `.initcall` | initcall登録 | 定義シンボル数（`nm --defined-only`） | グローバル定義 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 変更前tree・旧probe（3.959MB、参考基準） | 3,959,460 B | 561,904 B | 296 B | 37 | 130,199 | 未記録 |
| 対照: initcall除外前（現在のtrap/task対処済み、initcallマクロcfgのみ一時解除） | 3,867,684 B | 561,368 B | 296 B | 37 | 127,390 | 2,794 |
| 現在（initcall除外 + trap/ABIルート除外）typed | 702,176 B | 146,368 B | 0 B | 0 | 27,002 | 720 |
| 現在（同）fallback | 712,194 B | 147,176 B | 0 B | 0 | 27,246 | 724 |
| default構成（全feature、通常boot経路）参考 | 4,986,858 B | 645,896 B | 336 B | 42 | 160,272 | 3,495 |

- 注: 旧probe（3,959,460 B）はアプリの内容が現在の typed probe と完全には同一でない（旧probeは `syscall_const::<1>`（未対応番号）と `exit_group`、現在は shim `write` + `exit_group`）。厳密な initcall 除外前後は、同じ現在のソース・同じ typed probe で initcallマクロの `#[cfg(not(feature = "unikernel"))]` のみを一時的に外して再リンクした対照値 3,867,684 B と 702,176 B の比較（9.4.1）を正とする。除外前後差は `.text` **-3,165,508 B（-81.8%）**、`.rodata` **-415,000 B**、initcall登録 **37 -> 0**、`.initcall` **296 -> 0 B**、定義シンボル **127,390 -> 27,002**、グローバル定義 **2,794 -> 720**。
- 事実（落ちたもの）: 変更後は `nm -C` で `register_linux_abi`、`dispatch_standard_common_syscall`、`dispatch_common_syscall`、`syscall_dispatcher`、`syscall_handler_number`、`fs::sys_read`/`sys_write`/`sys_openat` 等のトラップ用Linuxハンドラ、`scarlet::executor::`（0件）が存在しない。`.initcall` は0 B、`__*INITCALL__` 静的シンボルは0件。`syscall_const` と `scarlet_unikernel_linux_syscall` は typed 構成では出ず、fallback 構成では後者のみ出る。
- 事実（残ったもの）: `.limine_requests` 648 B、boot本体（`limine_entry`/`start_kernel`/`prepare_bare_metal_memory`）、`arch_kernel_trap_handler` 経由の例外/スケジューラ/VM/task/IPC/device glue（9.1参照）。これらは initcall ではなく boot/trap/Task構造由来である。

### 9.4.1 同一probeでのinitcall除外前後（対照測定）

事実: `/tmp/opencode/unikernel-probe` の typed ビルド（shim `write` + `exit_group`）で、現在の tree から `kernel/src/initcall/{early,driver,late}.rs` の `#[cfg(not(feature = "unikernel"))]` 3行だけを一時的に外してビルドし、直後に元へ戻した。条件は9.4のとおりで、trap syscallアームと `Task::default_abi` の対処は入ったままである。

- initcall除外前: `.text` 3,867,684 B、`.rodata` 561,368 B、`.initcall` 296 B、`__*INITCALL__` 37件。`dispatch_standard_common_syscall` (0xffffffff801d4384)、`register_linux_abi` (0xffffffff8015e624)、`fs::sys_openat`、`fs::read_args`、`time::clock_gettime_args` が存在。定義シンボル127,390、グローバル定義2,794、textシンボル107,803。
- initcall除外後（現在のtyped）: `.text` 702,176 B、`.rodata` 146,368 B、`.initcall` 0 B、`__*INITCALL__` 0件。上記シンボルは消え、直接経路の `fs::write_args` と `direct::exit_with_group` 等だけが残る。定義シンボル27,002、グローバル定義720、textシンボル20,958。
- 差分: `.text` -3,165,508 B（-81.8%）、`.rodata` -415,000 B、定義シンボル -100,388、textシンボル -86,845。

### 9.4.2 default構成との比較

default構成（`scarlet` の default features 全有効、`unikernel` なし）でも同じprobe BSP・同じリンカ条件で実リンクできた（debug=0とコンパイルキャッシュにより、前回の900秒タイムアウトから3分59秒で完了）。probeの `scarlet_unikernel_main` は default boot では呼ばれない。

- 事実: defaultの `.text` は **4,986,858 B**、`.rodata` 645,896 B、`.initcall` 336 B、initcall登録42件、定義シンボル160,272、グローバル定義3,495、textシンボル137,220、ELF 22M。`size -A` 合計14,985,085 B。
- unikernel typed（702,176 B）との差: `.text` **-4,284,682 B（-85.9%）**、`.rodata` -499,528 B、`.initcall` 336 -> 0 B、initcall登録 42 -> 0、定義シンボル160,272 -> 27,002、グローバル定義3,495 -> 720。ただし default は `network`/`hypervisor`/全ABIを含み通常boot経路を通る構成であり、差は feature 構成と boot 経路（initcall・trap/ABI登録）の合計である。

### 9.4.3 KERNEL_STACKの.data/.bss区別とrelease相当測定

**コード上の事実**

- `kernel/src/mem/mod.rs:50-61` の `KERNEL_STACK_PATTERN` は、`#[cfg(debug_assertions)]` では `0xdeadbeef`、`#[cfg(not(debug_assertions))]` では `0` である。
- `KERNEL_STACK` は `#[unsafe(no_mangle)] pub static mut KERNEL_STACK: Stack` で、配列長は `STACK_SIZE / 4 * MAX_NUM_CPUS`、サイズは `STACK_SIZE * MAX_NUM_CPUS` = `0x800000` B（8 MiB = 8,388,608 B）。非ゼロ初期化のdevでは `.data`（PROGBITS）に実体が入り型 `D`、ゼロ初期化のrelease相当では `.bss`（NOBITS）に入り型 `B` になる。`.bss` は起動時の `init_bss()` でゼロクリアされる。
- したがってdev測定の `.data` 約8MiBはアプリの静的データではなく `KERNEL_STACK` の初期化パターンであり、ファイルとして運ぶイメージサイズとして読んではいけない。

**測定条件（9.4と同一、差分のみ `debug_assertions`）**

- 9.4と同じ `/tmp/opencode/unikernel-probe`、同じ typed/fallback ソース、同じ `dev` プロファイル（`opt-level=3`, `debug=0`, `incremental=false`）、LTOなし、既定codegen-units、target `kernel/targets/riscv64gc-unknown-none-elf.json`、リンカ `rust-lld`、リンカスクリプト `kernel/lds/riscv64_limine.ld`、`-C link-arg=--gc-sections`。
- dev（`debug_assertions` 有効）: `/tmp/opencode/unikernel-probe` で `CARGO_TARGET_DIR=<worktree>/kernel/target cargo build --offline --bin typed --bin fallback`。
- release相当（`debug_assertions` 無効）: プロファイル設定として依存クレート全体と `build-std` に効く方法で実リンクした。probeをコピーして `[profile.dev]` に `debug-assertions = false` を追記する方法、または同じprobeで `CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=false` を付ける方法を使った（typedは両手法で同一値、下表のtyped/fallback数値は環境変数上書きで取得）。`--release` は使わず（`opt-level` やLTO既定値など他条件が変わるため）、9.4との差分は `debug_assertions` の有効/無効だけである。
- 測定コマンド例: `cd /tmp/opencode/unikernel-probe && CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=false CARGO_TARGET_DIR=<worktree>/kernel/target cargo build --offline --bin typed --bin fallback`。その後 `stat -c '%s' <ELF>`、`size -A <ELF>`、`nm -S --size-sort <ELF>` で `KERNEL_STACK`、`readelf -sW`/`readelf -SW` で型とセクションを確認した。ビルド時間はこの環境で dev 3分09秒、release相当 5分08秒。

**測定結果（riscv64、バイト）**

| 構成 | `.text` | `.rodata` | `.data` | `.bss` | ELFファイルサイズ |
| --- | ---: | ---: | ---: | ---: | ---: |
| dev typed（`debug_assertions` 有効） | 702,176 | 146,368 | 8,398,528 | 682,240 | 10,684,560 |
| release相当 typed（無効） | 519,902 | 76,360 | 6,888 | 9,072,640 | 1,381,616 |
| dev fallback（有効） | 712,194 | 147,176 | 8,398,528 | 682,240 | 10,704,256 |
| release相当 fallback（無効） | 531,566 | 78,040 | 7,016 | 9,072,640 | 1,411,400 |

- 差分（typed）: `.text` -182,274 B（-26.0%）、`.rodata` -70,008 B（-47.8%）、`.data` -8,391,640 B、`.bss` +8,390,400 B、ELFファイルサイズ -9,302,944 B（-87.1%）。
- 差分（fallback）: `.text` -180,628 B（-25.4%）、`.rodata` -69,136 B（-47.0%）、`.data` -8,391,512 B、`.bss` +8,390,400 B、ELFファイルサイズ -9,292,856 B（-86.8%）。
- `KERNEL_STACK` シンボル（`nm -S` / `readelf -sW`）:
  - dev typed: `D KERNEL_STACK`、サイズ `0x800000`（8,388,608 B）、セクションindex 8（`.data`）、アドレス `0xffffffff800d3000`。dev fallbackも `D`・`0x800000` B・`.data`（index 8、`0xffffffff800d5000`）。
  - release相当 typed: `B KERNEL_STACK`、サイズ `0x800000` B、セクションindex 9（`.bss`）、アドレス `0xffffffff80134000`。release相当 fallbackも `B`・`0x800000` B・`.bss`（index 9、`0xffffffff80138000`）。
  - 事実: `KERNEL_STACK` はdevの `.data` からrelease相当の `.bss` へ移動し、シンボル型も `D` から `B` に変わった。release相当のELFでもシンボル自体は存在し、配置が移るだけである。`.data` の約8MiB減と `.bss` の約8MiB増はこれによる。
- 補足（事実）: release相当では `.text` も 702,176 B -> 519,902 B、`.rodata` も 146,368 B -> 76,360 B と減った。`debug_assertions` 以外の条件は揃えているため、条件差分によるものと解釈できる（原因の詳細な内訳は未分析）。
- 参考（9.4.2のdefault構成、同じくdev相当で `debug_assertions` 有効）: `.data` 8,400,304 B、`.bss` 684,544 B、`KERNEL_STACK` は `D`・`0x800000` B。defaultでも同じく8MiBが `.data` に載る。

**イメージサイズと実行時メモリの区別**

- ファイルとして運ぶ分（ロード対象の初期化データ）: `.text`+`.rodata`+`.data` は dev typed 9,247,072 B / dev fallback 9,257,898 B、release相当 typed 603,150 B / fallback 616,622 B。固定の `.limine_requests` 648 B、`.init` 8 B、`.trampoline` 4,096 B等を含むLOADセグメントのファイル占有量（`readelf -lW` の filesz合計）は dev typed 9,252,072 B / fallback 9,262,898 B、release相当 typed 608,150 B / fallback 621,622 B。ELFファイルサイズ（上表）は未stripのシンボルテーブル・文字列テーブル・セクション配置を含むため、ロード対象のファイル占有量より大きい。
- 実行時メモリ: `.bss` を含む静的確保量は `.text`+`.rodata`+`.data`+`.bss` で dev typed 9,929,312 B / fallback 9,940,138 B、release相当 typed 9,675,790 B / fallback 9,689,262 B。別途 `.fdt_reserved` 262,144 B（NOBITS、両構成共通）がある。release相当ではファイルから8MiBが消える一方、実行時には `KERNEL_STACK` が `.bss` として8MiBを占有するため、実行時メモリはほとんど変わらない。
- 注意: devの `.data` 8,398,528 Bには `KERNEL_STACK` 8,388,608 Bが含まれる（残り9,920 B）。この8MiBをアプリのデータサイズや配布イメージサイズとして扱わないこと。ファイルサイズの比較ではrelease相当が実態に近く、devの値はデバッグ用スタック初期化を含む。

### 9.5 型付き入口と番号fallbackのDCE・生成コード差

**事実（DCE、現在の数値）**

- typed 構成（shim の `write` と `exit_group`）の `.text` は702,176 B、fallback構成は712,194 Bで、fallbackの方が **+10,018 B**（`.rodata` も +808 B、定義シンボル +244、グローバル定義 +4）大きい。
- typed 構成で残る直接ハンドラは `fs::write_args` と `direct::exit_with_group`（および `write` / `_exit` / `exit` / `exit_group` / `scarlet_unikernel_linux_write` / `scarlet_unikernel_linux_exit_group` の shim/C入口）だけである。`fs::read_args`、`time::clock_gettime_args`、`direct::exit_with`、`scarlet_unikernel_linux_syscall` は存在しない。`fs::write_args` は 0x284 = 644 B、`direct::exit_with_group` は 0xac = 172 B、`scarlet_unikernel_linux_write` は 0xc0 = 192 B、shim `write` は 0x36 = 54 B。
- fallback 構成では上記に加えて `fs::read_args` (0x53e = 1,342 B)、`time::clock_gettime_args` (0x25c = 604 B)、`direct::exit_with` (0xaa = 170 B) と `scarlet_unikernel_linux_syscall` (0x1d6 = 470 B) が残り、`log::read_to_user` / `signal` / `WALL_CLOCK` 等の依存も増える。fallback の `scarlet_unikernel_linux_syscall` は `li a5,0x5c` / `li a5,0x3f` / `li a5,0x40` と番号を実行時に比較して分岐し、各分岐から `fs::write_args` / `time::clock_gettime_args` / `fs::read_args` / `direct_generated::exit` / `direct_generated::exit_group` を `jalr` で直接呼ぶ（逆アセンブル確認、間接関数ポインタ呼び出しは無いが実行時matchは残る）。
- typed の `write` は `scarlet_unikernel_linux_write` を `auipc`+`jalr` で直接呼び、`scarlet_unikernel_linux_write` は `lock` の後 `fs::write_args` を直接 `jalr` で呼ぶ（アドレス `0xffffffff800a37ee` で call、match比較なし）。`scarlet_unikernel_linux_exit_group` (0x12=18 B) は `direct::exit_with_group` を直接呼ぶ。間接呼び出し・番号match・dispatch表は typed 経路のいずれにも現れない。
- `syscall_const::<64>` のようなconst generic入口はマクロ生成の定数パターンで、monomorphize時に `write` と同じ直接呼び出しになる設計だが、今回のprobeはshim経由でリンクしたため、const generic版単体の逆アセンブルは個別に実施していない（9.6に未実施として記録）。

### 9.6 検証コマンドと結果

環境: `/home/hatch/.cargo/bin/cargo`（`rustc 1.94.0-nightly`）。`kernel` ディレクトリで実行し、すべて `--locked` 付き。

| 構成 | コマンド（`cargo check` に続くもの） | 結果 |
| --- | --- | --- |
| 通常 riscv64 lib | なし | 成功（13.01s） |
| 通常 riscv64 tests | `--tests` | 成功（14.42s） |
| 通常 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json` | 成功 |
| 通常 aarch64 tests | `--target targets/aarch64-unknown-none-elf.json --tests` | 成功 |
| unikernel+abi-linux riscv64 lib | `--no-default-features --features "user-fpu,user-vector,limine,unikernel,abi-linux"` | 成功 |
| unikernel+abi-linux riscv64 tests | 上記 + `--tests` | 成功（12.53s） |
| unikernel+abi-linux aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,limine,unikernel,abi-linux"` | 成功 |
| unikernel+abi-linux aarch64 tests | 上記 + `--tests` | 成功 |
| unikernelのみ riscv64 lib | `--no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功（8.33s） |
| unikernelのみ riscv64 tests | 上記 + `--tests` | 成功（10.25s） |
| unikernelのみ aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功 |
| unikernelのみ aarch64 tests | 上記 + `--tests` | 成功 |

その他:

- `cargo check --offline --manifest-path user/lib/scarlet-unikernel-shim/Cargo.toml`（host）: 成功。
- 実リンク: `/tmp/opencode/unikernel-probe` で `CARGO_TARGET_DIR=<worktree>/kernel/target cargo build --offline --bin typed --bin fallback`: 成功（typed/fallback のELF生成、約2分48秒、`--gc-sections`付き）。
- `git diff --check`: 成功（空白エラーなし）。
- `cargo fmt -- --check`: 実行不可（従来どおり nightly toolchain に rustfmt が無い）。手動で既存整形に合わせた。
- 未実施: QEMU実行、実BSP/正規イメージビルド、`syscall_const`単体probeの逆アセンブル。default構成の実リンクは上記9.4.2のとおり実施した。

### 9.7 未対応・判断待ちの更新

**今回解消した残課題（第8.1章の項目）**

- 8.1-3「initcallのunikernel除外」は、マクロ側の `#[cfg(not(feature = "unikernel"))]` で実施し、37件の登録を0件にした。`dispatch_standard_common_syscall` 等のリンク落ちを実リンクで確認した。
- 8.1-6 の計測手順は、`/tmp/opencode/unikernel-probe` と本章のコマンドで再現可能な形にした（ただしprobeはリポジトリ外の一時ディレクトリ）。

**未対応（事実）**

- unikernel 構成の `.text` は702,176 B（typed）/ 712,194 B（fallback）残る。内訳は boot/trap/例外ハンドラ、Task の VM/namespace/handle/credentials 構築、それらのglue。最小例外ハンドラと Task 構造分離は未実施。
- 型付き入口は `read`/`write`/`clock_gettime`/`exit`/`exit_group` の5件のみ。`close`/`getpid`/`openat` 等の追加は未対応。
- shim は最小機能のみで、`_start`、allocator、stdio、TLS、完全な `errno` 規約、atexit を持たない。外部musl/glibcの内部syscallスタブ置換は未対応。
- 実機/QEMU、正規BSPリンク、shimを用いたCアプリの実行確認は未実施。
- aarch64の実リンク測定は未実施（`cargo check` のみ）。

**判断待ち**

- unikernel の残存 702KB をさらに削るため、最小トラップ/例外ハンドラを新設して `trap_init` の `arch_kernel_trap_handler` 参照を切るか、`Task` から `VirtualMemoryManager`/`MountNamespace`/credentials を分離するか。前者はフォールト時の診断情報が減り、後者は Task の大規模な構造変更になる。
- `user/lib/scarlet-unikernel-shim` を workspace に登録して配布するか、アプリ側テンプレートとして残すか。`__errno_location` 等のシンボル名が実libcと衝突するため、静的リンク専用とする前提を正式化するか。
- `read`/`write`/`clock_gettime` 等の C ABI 型（`usize` か `size_t`/`ssize_t`、`clockid_t` の `i32`）と、shim の `exit` が `exit_group` を呼ぶ契約を正式仕様にするか。
- 既存の Native 直接入口 `scarlet_unikernel_syscall[_u64]` はレガシー facade 用fallbackとして残した。`scarlet-sys` に unikernel backend を追加するかは引き続き未決。

## 10. 追撃フェーズ3（2026-12-16 続き）: 合成Trapframe、musl静的hello到達点、ドライバ選択骨格

本章は第9章の後続作業の記録である。作業ツリーは同じ `work/unikernel-review` で、コミット・pushはしていない。前回セッションは実装・測定の途中で接続エラーにより中断したため、残作業（合成Trapframeの監査、musl静的helloの到達点確定、ドライバ棚卸し、サイズ測定、検証、資料追記）を完了した。数値の条件は各節に明記する。事実と推測は分けて記す。

今回の新規・主要変更ファイル:

- `kernel/src/unikernel_drivers.rs`（新規）: unikernel BSP向けの明示的ドライバ初期化リスト骨格。
- `kernel/src/abi/linux/generic/direct.rs`: `invoke_synthetic`（スタック上に合成した `Trapframe` で具体ハンドラを直接呼ぶ）と監査コメント。
- `kernel/src/abi/linux/generic/macros.rs` / `mod.rs`: `syscall_table!` の `; synthetic { ... }` 節と58件の合成Trapframe定義。型付きRust入口・Cシンボル・const generic・実行時番号fallbackを同じ定義表から生成。
- `kernel/src/abi/linux/generic/fs.rs`: 直接呼び出し用の `read_args`/`write_args` コア（`waiting_frame=None` で待機を拒否）、`sys_vectored_io` の direct buffer 用 EAGAIN とページ事前検証の省略。
- `kernel/src/arch/riscv/mod.rs`: 直接呼び出しタスクでは `increment_pc_next` を無効化（AArch64は元々no-op）。
- `kernel/src/task/mod.rs` / `kernel/src/unikernel.rs`: 単一タスクの公開（`mytask()` 経由）と `unikernel_entry` からのドライバ・ABI初期化呼び出し。
- `user/lib/scarlet-unikernel-shim/`: Rust最小shim、生成Cシンボルの宣言ヘッダ、muslの代替としてのフリースタンディングC `minicrt.c`/`hello.c` とREADME。
- 本資料 `UNIKERNEL_STD.md` 第10章、`UNIKERNEL_PHASE2.md` 第10章（要点）。

### 10.1 背景の訂正と方針

- **事実（背景の訂正）**: ScarletのLinux互換ABIではDebian userspace（glibc）が既に動作しており、syscallハンドラのカバレッジはそこで証明済みである。muslを選ぶ理由はカバレッジ不足ではなく、静的muslのsyscall継ぎ目（`src/internal/syscall.h` とアーキテクチャ別 `syscall_arch.h` の `__syscall0..6`）がインラインasmや内部ヘルパーに集約されており、ソースレベルで直接呼び出しに差し替えやすいことである。この背景を `user/lib/scarlet-unikernel-shim/README.md` と本章に明記した。
- **方針転換（事実）**: 全syscallのTrapframe非依存コアを抽出する方式はやめた。既に抽出済みの5件（`read`/`write`/`clock_gettime`/`exit`/`exit_group`）だけを高速経路として残し、それ以外の対応syscallはスタック上に合成した `Trapframe` にsyscall番号と6引数を詰めて既存の具体ハンドラを直接呼び、戻り値をそのまま返す。
- **dispatch表を経由しない（事実）**: 生成された型付きラッパは `invoke_synthetic` にモノモルフ化されたクロージャとして具体ハンドラを渡す。`dispatch_standard_common_syscall` / `dispatch_common_syscall` / `syscall_dispatcher` やトラップベクタは経由しない。ラッパから参照されたハンドラだけが残り、未使用ハンドラは `--gc-sections` で落ちる。番号fallback（`syscall` と `scarlet_unikernel_linux_syscall`）は未改変の単一syscallスタブ用に残すが、型付き経路や関数ごとshimからは参照しない。

### 10.2 合成Trapframe方式の実装と対象・未対応

**実装（事実）**

- `direct.rs` の `invoke_synthetic(handler, number, args)` は `Trapframe::new()` をスタックに作り、`set_syscall_number(number)` と `set_arg(0..6, ...)` を設定し、`STATE` の単一 `LinuxAbi` をロックして `handler(&mut abi, &mut trapframe)` を呼び、その `usize` 戻り値を返す。フレームは関数復帰で破棄され、trap returnは行わない。
- `mytask()` は unikernel では leak した単一タスク（`UNIKERNEL_CURRENT_TASK`）を返すため、既存ハンドラ内の `mytask().unwrap()` や fd/handle table 操作はそのまま動く。バッファは `task.uses_direct_kernel_buffers()` により共有カーネルアドレスとして直接コピーされる。
- `macros.rs` の `syscall_table!` は1つの定義表から、直接節（`direct`）と合成節（`synthetic`）のそれぞれについて型付きRust関数、`#[unsafe(no_mangle)] extern "C" fn scarlet_unikernel_linux_<name>`、`syscall_const::<NUMBER>` の定数アーム、実行時番号 `syscall` のmatchアームを生成する。番号は `Syscall::<Variant> as usize` から取るためトラップ表と乖離しない。
- 標準のLinuxトラップ経路（通常構成の `syscall_table!` トラップ表と各 `sys_*` ハンドラの `increment_pc_next` 等）は変更していない。`direct_generated` モジュールは `#[cfg(feature = "unikernel")]` のみ。
- 逆アセンブル確認（事実）: release相当 `c-hello` の `scarlet_unikernel_linux_writev` はスタック上に合成フレーム（引数6個を `Trapframe` 相当の領域へ格納）を作り、`STATE` のロック後に `fs::sys_vectored_io` へ `jalr` で直接呼び出している。`dispatch_standard_common_syscall` や番号matchは経路に現れない。

**トラップ前提の副作用の棚卸し（事実）**

- 戻り先PC操作: `increment_pc_next` は RISC-V では `task.uses_direct_kernel_buffers()` が立っていると早期returnする。AArch64の `increment_pc_next` は元々no-opであり、合成フレームでは `elr`/`spsr` を操作しない。合成フレームの `epc`/`elr` は初期値のままで、ハンドラがPCを進めても戻り値には影響しない。
- フレームの戻り値・引数・TLS書き換え: 合成対象58件のハンドラ本体を確認した範囲では、フレームに対して `get_arg` と `increment_pc_next` のみを呼び、`set_pc`/`set_return_value`/`set_tls_pointer`/`set_arg` やフレーム保存は行っていない。戻り値はハンドラの `usize` 返却値を直接返す。`sys_ioctl` は `ioctl_for_task` にフレームを渡すが、`hypervisor` 無効の今回構成ではKVM分岐はコンパイルされず、残りの処理は引数読み出しのみである（拡張ABIがフレームを書き換える場合は将来の監査対象）。
- ブロッキング: `read_args`/`write_args` は直接入口から `waiting_frame=None` で呼ばれ、待機が必要な場合は `EAGAIN`/`ENOSYS` を返して `schedule(frame)` を呼ばない。`sys_vectored_io` は unikernel の direct buffer タスクで `WouldBlock` になると `wait_until_ready` の前に `EAGAIN` を返す。さらに direct buffer では `task.vm_manager` のユーザページ事前検証を省略するよう修正した（共有カーネルアドレスにはユーザVMA翻訳が無いため）。`sys_vectored_io` の読み書きループに `schedule` は到達しない。
- 割り込み状態・フレーム保存: 合成経路は割り込みを有効化/無効化する処理や、スケジューラへのフレーム保存・復元を行わない。`STATE` の `IrqSpinLock` によるローカルな割り込みフラグの保存復元だけが行われる。

**対象（事実）**

- トラップ表の総数は185件。直接入口は次の63件（高速5件 + 合成Trapframe58件）。
  - 高速経路5件: `read`, `write`, `clock_gettime`, `exit`, `exit_group`。
  - 合成Trapframe58件: `brk`, `mmap`, `munmap`, `mprotect`, `madvise`, `mremap`, `msync`, `mlock`, `munlock`, `mlockall`, `munlockall`, `mincore`, `mlock2`, `set_tid_address`, `set_robust_list`, `sigaltstack`, `rt_sigaction`, `rt_sigprocmask`, `ioctl`, `writev`, `readv`, `lseek`, `close`, `fcntl`, `dup`, `dup3`, `getpid`, `getppid`, `gettid`, `getuid`, `geteuid`, `getgid`, `getegid`, `getresuid`, `getresgid`, `uname`, `prlimit64`, `getrlimit`, `sysinfo`, `clock_getres`, `gettimeofday`, `getrandom`, `membarrier`, `prctl`, `getcpu`, `getcwd`, `newfstatat`, `fstat`, `statx`, `readlinkat`, `pipe2`, `getrusage`, `sched_getaffinity`, `sched_get_priority_max`, `sched_get_priority_min`, `getgroups`, `capget`, `capset`。
- **生成ラッパとリンク残存の関係（事実）**: ソース上は63エントリ（Rust関数・Cシンボル・const genericアーム・番号fallbackアーム）が生成される。しかし前述のとおり実際にリンクされるのは参照されたものだけである。release相当ELFの実測では、typed構成は C シンボル `scarlet_unikernel_linux_write` / `_exit_group` の2件と `fs::write_args` / `direct::exit_with_group` だけが残り、合成ハンドラシンボルは0件、`scarlet_unikernel_linux_syscall` も0件だった。fallback構成は `scarlet_unikernel_linux_syscall` と `fs::write_args` / `fs::read_args` / `time::clock_gettime_args` / `direct::exit_with_group`、および実行時matchが参照する合成ハンドラ群（generic `sys_*` シンボル48件、うち46件が合成58件の名前と一致。`readv`/`writev` は共通の `sys_vectored_io`）を保持し、`.text` が大きく増えた。c-hello構成は C シンボル10件（`brk`, `mmap`, `set_tid_address`, `set_robust_list`, `rt_sigaction`, `rt_sigprocmask`, `ioctl`, `writev`, `getrandom`, `exit_group`）と、対応する合成ハンドラ9件（上記8件＋`writev` の実体 `fs::sys_vectored_io`）および `direct::exit_with_group` だけを残した。いずれの構成でも `dispatch_standard_common_syscall` / `dispatch_common_syscall` / `syscall_dispatcher` / `direct::invoke_synthetic`（インライン化で消える）は現れなかった。

**未対応（事実と理由）**

- トラップ表の残り122件は direct/synthetic 節に存在しないため、型付きRust関数も `scarlet_unikernel_linux_*` Cシンボルも生成されない（コンパイル/リンク時に呼べないことで明示される）。番号fallbackで呼んだ場合は `-ENOSYS` を返す。
- 本物のフレーム・保存文脈が要るもの: `clone`（fork/thread作成）、`execve`、`wait4`/`waitid`、`rt_sigtimedwait`、`rt_sigqueueinfo`、`kill`/`tgkill`/`tkill`、`signalfd4`、`futex`、`nanosleep`/`clock_nanosleep`、`ppoll`/`pselect6`/`epoll_*`、タイマー/eventfd/timerfd系等。合成フレームでは再開位置を保存できないため対象外。
- ブロッキングI/O・待機・シグナル配送・同期を含むもの（`readv`/`writev` は待機せず `EAGAIN` にする範囲だけ対応）、ソケット系（`socket`/`connect`/`accept`/`send*`/`recv*` 等）、VFSの変更・列挙系（`openat`、`getdents64`、`mount`/`umount2`、`unlinkat`、`renameat` 等）、`fsync`/`fdatasync`/`truncate` 等の未対応ハンドラをそのまま残した。`openat` が無いため、ファイルを開くlibc処理は `-ENOSYS` になる。
- `sigreturn` 相当の処理は合成対象に含めていない。シグナル配送自体が無い単一タスクではシグナルハンドラ復帰も起きない前提である。
- トラップ表に無いsyscall（例: `rseq`）は定義表外であり、番号fallbackでは `-ENOSYS` になる。

### 10.3 musl静的hello worldの到達点

**syscall継ぎ目の差し替え方法（判断と根拠）**

- 採用するのは **muslソース側のsyscall継ぎ目差し替え**（Unikraftのsyscall-shim方式、出典: <https://unikraft.org/docs/internals/syscall-shim>、関連ブログ: <https://unikraft.org/blog/2022-12-02-unikraft-releases-janus>）。muslのsyscall入口は `src/internal/syscall.h` と `arch/<arch>/syscall_arch.h` の `__syscall0..6` で、RISC-V/AArch64では `ecall`/`svc` のインラインasmや内部ヘルパーになっている（一般的なmusl実装の知識。このリポジトリにmuslソースは無いため、ソース上の行は未確認）。これらを `scarlet_unikernel_linux_*` への直接呼び出しに置換すれば、syscall番号を経由せず型付き入口に到達できる。
- リンク時のシンボル差し替え（`--wrap` や `__syscall` の定義差し替え）は採用しない。静的muslの内部syscallスタブは公開の単一 `__syscall` シンボルではなく hidden/インライン実装なので、未改変のlibc.aに対してシンボル名だけで差し替えることはできない。動的libc（musl/glibc）の内部スタブも同様である。既存の `scarlet_unikernel_linux_syscall` 番号fallbackは、未改変の単一syscallスタブを持つアプリ用の互換経路に留める。
- 既存の `user/lib/scarlet-unikernel-shim` は関数ごとのCシンボル（`read`/`write`/`clock_gettime`/`_exit`/`exit`/`exit_group`/`__errno_location`）を提供する最小shimであり、完全なlibcではない。muslをソース改変してビルドする場合も、最終的なCシンボルはこの形で直接入口へ結線できる。

**環境と代替検証（事実）**

- この環境にはmuslのソース・クロスツールチェーン（`musl-gcc`/`riscv64-linux-musl-gcc` 等）・QEMUが無い。muslツールチェーンの入手方法は、(a) Debian/Ubuntuの `musl-tools`（ホスト用。RISC-V/AArch64クロスには別途ツールチェーンが必要）、(b) musl.cc のクロスツールチェーン配布（musl本体はMITライセンス、ツールチェーン構成物はGPL等）、(c) <https://musl.libc.org/> のソースtarball（MITライセンス）をclang/lld等でクロスビルド、が考えられる。今回は外部バイナリ・ツールチェーンを取り込まず、ソース取得も行っていない。
- 代替として、`user/lib/scarlet-unikernel-shim/c/minicrt.c` と `hello.c` をフリースタンディングC（`clang --target=riscv64-unknown-none-elf -march=rv64imac -mabi=lp64`、`-ffreestanding -fno-stack-protector -fno-pic -O2`）でコンパイルし、`/tmp/opencode/unikernel-musl-probe` の `c-hello` としてカーネルに実リンクした。`minicrt.c` はmuslの起動時に近いsyscall列（`set_tid_address`, `set_robust_list`, `rt_sigaction`, `rt_sigprocmask`, `ioctl`, `getrandom`, `brk`）を呼び、`printf` を `writev` で、`malloc` を `mmap` で実装する。**これはmuslではなく、同じsyscall継ぎ目とリンク形を検証するための代替である**（`minicrt.c` のコメントと `c/README.md` に明記）。
- 到達点は「musl静的hello worldのリンク」ではなく「musl相当の起動syscall列＋`printf`/`malloc` を持つC hello worldの実リンク」までである。muslそのもののビルド・リンク、muslの `_start`/crt、auxv/スタック配置、TLS（`tp`）初期化は未実施。カーネルの起動は現在 `scarlet_unikernel_main`（Rustエントリ）から直接Cの `mini_crt_start` を呼ぶ形で、ELFローダやLinuxのユーザスタック/auxvは構成していない。musl実物を繋ぐには、BSPまたはCRTラッパがスタック・argc/argv/envp/auxvを用意してmuslの `_start` 相当を呼ぶ必要がある。
- muslの初期化に必要なsyscallの切り分け（事実: 今回の63件と照合）:
  - 合成/直接入口で対応: `brk`, `mmap`, `munmap`, `mprotect`, `set_tid_address`, `set_robust_list`, `rt_sigaction`, `rt_sigprocmask`, `sigaltstack`, `ioctl`, `writev`, `readv`, `getrandom`, `clock_gettime`/`clock_getres`/`gettimeofday`, `fstat`/`newfstatat`/`statx`, `lseek`, `close`, `fcntl`, `dup`/`dup3`, `getcwd`, `getpid`/`gettid`/資格情報系, `prlimit64`/`getrlimit`, `exit_group` 等。初期化で問題になりやすい `set_tid_address`・`set_robust_list`・`rt_sigaction`・`rt_sigprocmask`・`ioctl`・`getrandom`・`brk`・`writev` は揃っている。
  - 未対応で済む見込み（失敗を許容するか、helloでは呼ばれない）: `ioctl(TIOCGWINSZ)` 等の端末問い合わせの失敗（TTYでない場合の既定動作にフォールバックする、一般的なlibc動作。muslソース未確認のため推測）、任意ファイルの `openat`（標準出力のみのhelloでは不要。呼ばれれば `-ENOSYS`）、`rseq` 等の任意最適化。`getrandom` が失敗しても起動を続けるかはmusl実装依存であり未確認（今回の `sys_getrandom` は合成入口で呼べるが、乱数初期化の実行時確認は未実施）。
  - 未対応で実物のmuslでは追加対応が要るもの: `clone`/`futex`（pthreadやmallocのスレッド対応）、シグナル配送 (`kill`/`rt_sigreturn` 相当)、`execve`、`wait*`、`openat`/VFS、動的ローダ関連。単一タスク・静的hello（stdioをfd 1へ出すだけ）ならこれらは通常不要という見込みだが、musl実物でのリンク・実行確認は未実施。
- 実行確認: QEMUが環境に無いため未実行。代替はELFの実リンク、`nm` によるCシンボル到達確認、逆アセンブルによる直接呼び出し確認（10.5）。なお `mmap`/`brk` が返すアドレスへの直接アクセスは、現状 `task.vm_manager` のユーザVMA管理と単一カーネルアドレス空間の組み合わせで実行時に成立するか未検証であり、リンク成功だけでは保証しない（推測・要実行検証）。

### 10.4 ドライバ選択の骨格と棚卸し

**骨格（事実）**

- 新規 `kernel/src/unikernel_drivers.rs` は `DriverInit { name: &'static str, init: fn() }` と、ターゲット別（`riscv64` / `aarch64` / その他）の `SELECTED_DRIVERS: &[DriverInit]`、および `init_selected()` を提供する。`unikernel_entry` から `direct::init()` の前に `init_selected()` を呼ぶ。
- ベースラインの `SELECTED_DRIVERS` は全ターゲットで空である。理由は、musl hello段階ではコンソール出力にアーキテクチャのearly console（RISC-VはSBI debug console、AArch64はearlycon/earlyfbまたはboot時のFDT UART選択）だけで足り、割り込み・タイマ・デバイス列挙を必要としないため。
- `#[used]` initcallへは戻していない。`driver_initcall!`/`early_initcall!`/`late_initcall!` は引き続き `#[cfg(not(feature = "unikernel"))]` で登録静的オブジェクトを生成しない。選択ドライバを追加する際は、そのドライバの初期化関数を `pub(crate)` にしてリストへ追加し、選択されたものだけを直接呼ぶ。
- リンク確認（事実）: typed・fallback・c-hello の dev/release 全ELFで、`register_pl011`/`register_uart`/`register_goldfish_rtc`/`register_pl031_rtc`/`register_kmsg_device`/`register_random_devices` などのドライバ登録関数、`DeviceManager::{get_manager, register_driver, register_device, populate_devices}`、`__*INITCALL__` シンボル、`.initcall` セクション（0 B）が含まれないことを `nm`/`readelf` で確認した。`drivers/` の名称文字列もELFに現れない。なお `DeviceManager::get_device` のみ1シンボル残るが、これは既存Task/core glueからの参照であり、ドライバ登録・probe経路はリンクされていない。選択ドライバが0件のため、未選択ドライバがリンクから落ちることを確認できた。

**棚卸し（事実、`kernel/src` のイニシャライザ登録を数えたもの）**

- `driver_initcall!` の有効な登録箇所は36個（ほかに旧位置のコメントアウトが2行: `drivers/pic/gic.rs`、`drivers/pic/plic.rs`。これらは現在 `early_initcall!` 側へ移動済み）。`early_initcall!` は8箇所、`late_initcall!` は10箇所ある。いずれもunikernel構成では登録されない。

| 分類 | 箇所数 | 主な登録（ファイル） | hello段階の要否・備考 |
| --- | ---: | --- | --- |
| コンソール/早期出力 | 0（earlyconはboot処理） | RISC-V `arch/riscv/earlycon.rs`（SBI）、AArch64 `arch/aarch64/earlycon.rs`/`earlyfb`（FDT UART/フレームバッファ） | 既存のearlyconで出力可能。ドライバ初期化不要 |
| UARTドライバ | 3 | `uart/pl011.rs`（AArch64）、`uart/virt.rs`、`uart/qcom_geni.rs` | FDTの `PlatformDeviceDriver` 経由。TTY/割り込みが要る段階で検討 |
| RTC | 2 | `rtc/goldfish.rs`、`rtc/pl031.rs` | helloでは不要（時刻が必要ならタイマ/RTC選択を追加） |
| 割込み・タイマ制御 | 1（+ early 8） | `pic/clint.rs`（driver_initcall）、`early_initcall`: `arm_generic_timer`, `gic`, `gicv3`, `plic`, `sbi_ipi`, `sbi_timer`, `sstc`, `graphics/simple_framebuffer` | unikernelでは全initcall除外。実機で割込み/タイマを使うならBSPごとに明示選択・直接初期化が必要 |
| VirtIO | 2 | `virtio/device/mod.rs`（virtio-mmio: block/net/gpu/input/rng/sound等）、`virtio/pci.rs`（PCI: block/net/gpu/sound/video等） | `DeviceManager`/PCIe/FDT/割込み依存。helloでは不要。virtio-consoleは型定義はあるが現状のprobe matchにarmが無い |
| ファイルシステム | 7 | `fs/vfs_v2/drivers/{cpiofs,devfs,devpts,ext2,fat32,overlayfs,tmpfs}` | 直接呼び出しhelloはVFS未使用のため不要 |
| ABI/セキュリティ/その他 | 6 | Android binder filesystem/security、KVM、cgroup、Linux device_tree、power_supply | 通常boot向け。helloでは不要 |
| IOMMU/入力/クロック/MMC/USB/特殊/乱数 | 21 | `arm_smmu_v2`、`uinput`、`clk/fixed`、`sdhci/pci`、`special/{cpufreq,cpuinfo,devfreq,interrupts,kmsg,net_profile,null,power_supply,thermal}`、`usb/xhci`、`random` | FDT/PCIe/DeviceManager/割込み依存。helloでは不要 |

- **probeの扱いと選択肢（事実＋推測）**:
  1. FDT/PCIe列挙を残す場合: `start_kernel` はすでに `FdtManager` を初期化しているが、`DeviceManager::populate_devices_from_source`、ドライバ登録、`InterruptManager`、`PciBus::scan_and_register` を呼ぶ経路が必要になり、現在の初期化リスト骨格からはリンクが大きくなる。`populate_devices_from_fdt` は優先度別に全ドライバ登録を走査するため、選択ドライバ以外を落とす設計とは両立しにくい。
  2. BSPがデバイスを静的に渡す場合: 各ドライバの初期化関数を `DeviceManager`/FDTに依存しない「静的な基底アドレス・IRQ番号・設定を受け取る関数」へ分離し、`SELECTED_DRIVERS` から直接呼ぶ。選択ドライバだけがリンクされ、レジストリをリンクしない。ただし現行の多くのドライバは `PlatformDeviceDriver`/`PciDeviceDriver` 登録を前提としており、個別の分離作業が要る。
  3. レジストリを残して明示登録だけ呼ぶ場合: `DeviceManager` 自体はリンクされるが、登録関数を `SELECTED_DRIVERS` から直接呼び、`driver_initcall!` の一括登録には戻さない。初期実装は容易だが、依存グラフ（`DeviceManager`→probe/割込み）が残る。
- hello段階では1〜3のどれも実装せず、空リストの骨格と上記棚卸しに留めた。判断は10.7に列挙する。

### 10.5 サイズ測定

**測定条件（すべて共通）**

- 環境: `rustc 1.94.0-nightly`、host Linux x86_64、target `kernel/targets/riscv64gc-unknown-none-elf.json`、リンカ `rust-lld`、リンカスクリプト `kernel/lds/riscv64_limine.ld`、`-C link-arg=--gc-sections`。
- プロファイル: `dev`（`opt-level = 3`, `debug = 0`, `incremental = false`, `debug-assertions` 有効）と、release相当（同じ設定で `debug-assertions = false`。probeの `[profile.dev]` に追記した別ディレクトリで実リンクし、`--release` は使わない）。LTOなし、既定codegen-units、`--offline`。
- 対象: `/tmp/opencode/unikernel-probe`（`typed`: shimの`write`+`exit_group`、`fallback`: `scarlet_unikernel_linux_syscall(64,...)`+型付き`exit_group`）と `/tmp/opencode/unikernel-musl-probe`（`c-hello`: `minicrt.c`+`hello.c` をリンクし、Rustエントリから`mini_crt_start`を呼ぶ）。`c-hello` のCオブジェクトは上記clangオプションでコンパイル。
- 数値は `size -A`、`stat -c '%s'`、`readelf -SW`/`-lW`、`nm` で取得。dev/release相当のELFは同じprobeソースと同一カーネルからビルドした。本章の値は今回の最終ツリーの再測定であり、第9章の旧値とは異なる。

**実リンク結果（riscv64、バイト）**

| 構成 | プロファイル | `.text` | `.rodata` | `.data` | `.bss` | ELFファイルサイズ |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| typed | dev | 692,024 | 145,144 | 8,399,504 | 681,216 | 10,650,112 |
| typed | release相当 | 515,352 | 76,064 | 7,016 | 9,072,640 | 1,396,200 |
| fallback | dev | 975,518 | 183,936 | 8,399,504 | 681,216 | 11,428,624 |
| fallback | release相当 | 746,474 | 102,544 | 7,024 | 9,072,640 | 1,933,696 |
| c-hello | dev | 765,292 | 157,616 | 8,399,504 | 681,216 | 10,866,576 |
| c-hello | release相当 | 579,558 | 86,944 | 7,016 | 9,072,640 | 1,567,432 |
| default（参考・9.4.2の既存測定、再リンク未実施） | dev | 4,986,858 | 645,896 | 8,400,304 | 684,544 | 約22M |

- 注: defaultは第9.4.2章で同一条件により実リンクした既存測定値を参考として併記した。今回の追加変更は `direct`/`synthetic` の `#[cfg(feature = "unikernel")]` 経路とunikernel用タスク公開、`unused` 時はコンパイルされないドライバ骨格が中心なので、defaultの再リンクは行っていない。devのtyped/fallback/c-helloは `.initcall` 0 B、`__*INITCALL__` 0件。
- `.data` の大部分は `KERNEL_STACK`（`0x800000` = 8,388,608 B）である（第9.4.3章のとおり、devでは `0xdeadbeef` 初期化により `.data`、release相当ではゼロ初期化により `.bss` に入る）。今回のdev/release測定でも `KERNEL_STACK` は devで型 `D`・`.data`、release相当で型 `B`・`.bss`、サイズ `0x800000` B だった。したがってdevの `.data` 約8MiBはアプリの静的データではなく、イメージファイルサイズとして読まない。
- イメージサイズと実行時メモリ: release相当のc-helloでは `.text`+`.rodata`+`.data` = 673,518 B、LOADセグメントのfilesz合計 = 678,518 B（`.limine_requests` 648 B、`.init` 8 B、`.trampoline` 4,096 B等を含む）、ELFファイルサイズ = 1,567,432 B（シンボルテーブル等を含む）。実行時メモリは `.bss` を含む静的セクション合計で 9,746,158 B、LOADセグメントのmemsz合計で 10,014,478 B、さらに `.fdt_reserved` 262,144 B（NOBITS）がある。release相当のtypedはイメージ 598,432 B / LOAD filesz 603,432 B / ELF 1,396,200 B、実行時セクション 9,671,072 B / LOAD memsz 9,939,392 B。fallbackはイメージ 856,042 B / LOAD filesz 861,042 B / ELF 1,933,696 B、実行時セクション 9,928,682 B / LOAD memsz 10,196,994 B。dev c-helloは `.text`+`.rodata`+`.data` = 9,322,412 B、LOAD filesz 9,327,412 B、実行時セクション 10,003,628 B、ELF 10,866,576 B（8MiBの `KERNEL_STACK` をファイルに含む）。release相当でも8MiBの `KERNEL_STACK` は `.bss` として実行時メモリに残るため、ファイルサイズと実行時メモリは分けて扱う。
- typedとfallbackの差（合成Trapframe追加後の今回値）: fallbackはtypedより `.text` が devで +283,494 B、release相当で +231,122 B、`.rodata` が devで +38,792 B、release相当で +26,480 B大きい。fallbackの実行時番号matchが合成ハンドラ群を引き込むためであり、型付き直接入口のみ使うtyped/c-helloでは未使用ハンドラがDCEで落ちる。release相当のc-hello（579,558 B）はtyped（515,352 B）より +64,206 Bで、`printf`/`malloc`/起動syscall列の分だけ増える。

### 10.6 検証コマンドと結果

環境: `/home/hatch/.cargo/bin/cargo`（`rustc 1.94.0-nightly`）。`kernel` ディレクトリで `cargo check --locked` を実行し、出力は `/tmp/opencode/final-check-*.log` へリダイレクトした。

| 構成 | コマンド（`cargo check --locked` に続くもの） | 結果 |
| --- | --- | --- |
| 通常 riscv64 lib | なし | 成功 |
| 通常 riscv64 tests | `--tests` | 成功 |
| 通常 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json` | 成功 |
| 通常 aarch64 tests | `--target targets/aarch64-unknown-none-elf.json --tests` | 成功 |
| unikernel+abi-linux riscv64 lib | `--no-default-features --features "user-fpu,user-vector,limine,unikernel,abi-linux"` | 成功 |
| unikernel+abi-linux riscv64 tests | 上記 + `--tests` | 成功 |
| unikernel+abi-linux aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,limine,unikernel,abi-linux"` | 成功 |
| unikernel+abi-linux aarch64 tests | 上記 + `--tests` | 成功 |
| unikernelのみ riscv64 lib | `--no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功 |
| unikernelのみ riscv64 tests | 上記 + `--tests` | 成功 |
| unikernelのみ aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功 |
| unikernelのみ aarch64 tests | 上記 + `--tests` | 成功 |

上記は `--quiet` を付けて `/tmp/opencode/final-check-*.log` へリダイレクトし、12構成すべて `OK` を確認した（実行スクリプトは `/tmp/opencode/check12-final.sh`）。

その他:

- `cargo check --offline --manifest-path user/lib/scarlet-unikernel-shim/Cargo.toml`: 成功（host、4.32s）。
- 実リンク: `/tmp/opencode/unikernel-probe` と `/tmp/opencode/unikernel-musl-probe` の dev / release相当ビルドが成功（10.5）。
- `git diff --check`: 成功（空白エラーなし）。
- `cargo fmt -- --check`: 実行不可（nightly toolchain に rustfmt が無い）。手動で既存整形に合わせた。
- 未実施: QEMU/実機実行、正規BSPイメージビルド、musl実物のビルド・リンク、aarch64の実リンク測定（`cargo check` のみ）、合成フレーム経路の実行時テスト。

### 10.7 未対応・判断待ちの更新

**未対応（事実）**

- 合成Trapframe対象は58件、高速経路は5件。残り122件は `-ENOSYS` かつシンボル未生成。`openat`、VFS列挙・変更、ソケット、clone/fork/exec/wait、futex、シグナル配送・sigreturn、ブロッキング待機が必要なsyscallは未対応。
- ブロッキング系は合成フレームでは再開できないため、`read`/`write`/`readv`/`writev` は待機せず `EAGAIN`/`ENOSYS` を返す。通常のトラップ経路は従来どおり待機する。
- musl実物は未ビルド・未リンク。`_start`/CRT/auxv/スタック/TLS初期化、muslソースの `syscall_arch.h` 置換、静的muslのリンク手順は次段階。現在の到達点は代替C `minicrt` + `hello` の実リンクとシンボル確認まで。
- unikernelの残存 `.text` は引き続き boot/trap/例外/VM/Task構造由来（第9.1章）。ドライバ選択骨格は空リストのままで、実機向けのドライバ直接初期化・FDT/PCIe列挙は未実装。
- 実行時検証（QEMU/実機）は環境に無く未実施。特に `mmap`/`brk` が返した領域への直接アクセス、`sys_getrandom` の初期化、`writev` の実走は要確認。

**判断待ち**

- ドライバ選択の方針: FDT/PCIe列挙を残すか、BSPが静的なデバイス記述を渡して `SELECTED_DRIVERS` から直接初期化するか、`DeviceManager` 登録を明示呼び出しするか。依存グラフとドライバ改修量のトレードオフがある。
- 最初に選ぶ実機/BSP向けドライバセット（コンソール、タイマ、割込みコントローラ、virtio blk/net/console、RTC、乱数）と、優先度・初期化順。
- muslソースをどの形で取得・保守するか（musl.libc.orgのtarballをMITライセンス表示付きで取り込む、ツールチェーン側でビルドする、最小の自前CRT/libcを先に育てる）。`syscall_arch.h` の置換を `__syscall` フォールバック経由で段階移行するか、最初から型付きCシンボルへ直結するか。
- muslの `_start` を動かすための起動契約: BSPが初期スタックにargc/argv/envp/auxvを積んでmuslに渡すか、unikernel用の最小CRTを用意して `__libc_start_main` を呼ぶか。TLS（`tp`）を誰が設定するか。
- 未対応synthetic候補の追加優先度（例: `openat`、`fsync`、`getdents64`、`poll` の非ブロッキング版）。追加する場合は待機・フレーム副作用の監査を各ハンドラで行う必要がある。
- `read`/`write`/`clock_gettime` 等のC ABI型と、shimの `exit` が `exit_group` を呼ぶ契約の正式仕様化（第9.7章から継続）。
- 最小例外/フォールトハンドラと `Task` 構造分離による `.text` 削減（第9.7章から継続）。

## 11. QEMUでの初回実行と実行モデルの変更（2026-12-16）

第10章まではリンク確認のみだった。macOS + Nix dev shell の QEMU 11.1.0（`virt`、OpenSBI）で初めて実行し、見つかった不具合に合わせて実行モデルを変更した。

### 11.1 見つかった不具合

`mmap` と `brk` の原因はコードを読んで特定したもので、修正前の戻り値は直接確認していない。初回実行で観測したのは `malloc` の失敗である。ほかの行は実行時に観測した。

| 症状 | 原因 | 対処 |
| --- | --- | --- |
| `mmap` が常に `ENOMEM` | `kernel_vm_init` を飛ばしており、カーネルVMにルートページテーブルが無い | unikernelでも `kernel_vm_init` を実行する |
| `munmap`/`mprotect` がマッピングに届かない構造 | ページをカーネルVMへ、VMAをタスクVMへ二重登録していた | タスクVMをカーネルのページテーブルに結び付け、`mmap` の専用経路を削除 |
| `brk(0)` が 0 を返す | 開始番地が未設定 | `direct::BRK_BASE` を設定。開始番地より下への縮小は拒否 |
| トランポリンのマップでpanic | `> RAM` を付けたセクションには `. = ALIGN()` が効かず、境界がずれていた | リンカスクリプトから `MEMORY` 領域指定を除去 |
| 0以外の `exit_group` で停止しない | SBI SRSTの理由コードに0/1以外を渡し、拒否されて無限ループ | 失敗は常に1を渡す。実際の値はコンソールに出る |

### 11.2 実行モデルの変更

- **誤っていた前提**: 「合成Trapframeでは再開位置を保存できないので待機系は対象外」としていたが、`schedule()` は待機中の状態を Trapframe ではなくタスクのカーネルスタックに保存する。合成フレームは引数の受け渡しにしか使われない。
- **変更後**: アプリは通常のカーネルタスク（PID 1）としてスケジューラ上で動く（第13章でスケジューラは任意の部品になり、この形は `unikernel-scheduler` を選んだ場合に限る）。11.3で実行した待機系ハンドラは変更なしで動作した。trap経路と同じく、ハンドラの実行中は割り込みを禁止する。`EAGAIN` への読み替え、全syscallを直列化していた `STATE` ロック、`mytask()` の差し替えは削除した。`LinuxAbi` はタスクローカルに置く。
- **メモリ**: 匿名マッピングは通常と同じデマンドフォルトで、カーネル側のトラップハンドラが `unikernel::resolve_application_fault` で解決する。VMAの論理的な `User` ビットは残し、ページテーブルには反映しない（`needs_unprivileged_entry`）。カーネルの領域に重なる `munmap`/`MAP_FIXED`/`mremap` は拒否する。
- **BSPとの契約**: BSPは `scarlet_unikernel_platform_init` を定義し、割り込み・タイマーのコントローラを登録する。スケジューラ開始前にカーネルが呼ぶため、アプリからの `init_platform()` 呼び出しは不要になった。
- **直接入口の追加**: `nanosleep`, `clock_nanosleep`, `futex`, `sched_yield`, `ppoll`, `pselect6`, `eventfd2`, `epoll_create1`, `epoll_ctl`, `epoll_pwait`, `timerfd_create`, `timerfd_settime`, `timerfd_gettime`。

### 11.3 検証

当時は `projects/riscv64-qemu-virt-unikernel/tools/test.sh`（13.10で既存のプロジェクトの形に置き換えた）がビルド・起動・判定を行った。`c-hello` の52項目が成功した。内訳は、メモリ操作、sleep・futex・ppoll・pselect6・epoll・timerfdの待機とタイムアウト、eventfd、非ブロッキングのパイプ、未使用ページをバッファに渡した場合のデマンドフォルトなどである。`PROT_NONE` ページへのアクセスは例外になることを別途確認した。11.2で追加した入口はすべて一度は実行した。別タスクからの `FUTEX_WAKE` で起きる経路は、アプリのタスクが1つなので未確認である。通常構成のRISC-Vカーネルテストは2183件すべて成功した。

サイズ（`c-hello`、opt-level 3、バイト）:

| | .text | .rodata | .data | .bss |
| --- | ---: | ---: | ---: | ---: |
| 第10章（スケジューラなし） | 579,558 | 86,944 | 7,016 | 9,072,640 |
| 今回 | 770,728 | 126,744 | 72,604 | 9,068,544 |

`.text` は約191 KB増えた。スケジューラ・タイマー・タスクVMと追加したsyscallに加え、`hello.c` 自体も大きくなっているので、増分すべてが設計変更によるものではない。

### 11.4 制約

- **`getrandom` は暗号用途に使えない**: エントロピー源を登録していないため、既存の非暗号フォールバックの値を返す。TLSや鍵生成の前に、virtio-rng等の選択が必須である。
- カーネルタスクなので、計算だけを続けるアプリは横取りされない。待機するか `sched_yield` を呼ぶまで他のタスクは動かない。
- アプリのスタックは、スケジューラありではタスクのカーネルスタック（64 KiB）、なしではBSPのブートスタック（64 KiB）である。
- panic時は停止せずに止まったままになる。テストは時間制限で検出する。
- `clone`/`execve`/`sigreturn` は未対応。`openat` 等のVFS系は入口もファイルシステムの初期化も無い。
- AArch64は `cargo check` のみで、実行していない。
- `write`/`pwrite64`/`pread64`/`preadv2` 系には、`WouldBlock` のとき `schedule()` 後に `usize::MAX` を返し、trapによるsyscallの再実行を期待する分岐がある。直接呼び出しでは再実行されず、`-1` がそのまま返る。現在作れる対象（パイプ、eventfd）は内部で待つため到達しないが、TTYやソケットを加える前に直す必要がある。
- アプリのタスクVMはカーネルのASIDを共有するので、このタスクを破棄してはならない。現在は `exit` でイメージごと停止する。
- アプリのビルドは専用スクリプトで行い、`scarlet.toml` のプロジェクトビルドには統合していない。

### 11.5 libcのつなぎ方

対象はソースのあるアプリに限る（2026-12-16 決定）。無改造バイナリの互換は別機能とし、ここでは扱わない。

- **libcのsyscall入口を差し替える。** muslの `syscall_arch.h` 相当を、`scarlet_unikernel_linux_*` の直接呼び出しに置き換える。番号が定数の呼び出しは関数呼び出しに畳まれ、未使用のハンドラはリンク時に除去される。`__syscall_cp` も静的な呼び出しにする（キャンセルは非対応）。muslはアーキテクチャごとに `syscall_arch.h` を持つため、AArch64とRISC-Vの両方に同じ形で適用できる。
- 番号を実行時に受け取る入口は持たない（13.9）。muslの公開関数 `syscall()` のように番号が実行時に決まる呼び出しは扱わない。

ソフトフロートでのビルドと、起動時の引数・TLSの用意は13.11で実装した。

## 12. 先行研究の調査（2026-12-16）

論文と公式資料・ソースを読んで整理した。ページ番号は各論文PDFのもの。

### 12.1 比較

| | アプリとの接続 | 未使用部分の除去 | プロセスの概念 | スケジューラ |
| --- | --- | --- | --- | --- |
| Unikraft | musl/newlibを移植。syscall shimで関数呼び出しにする | micro-library単位のKconfig選択＋DCE/LTO | なし（`posix-process` は任意。3段階） | 任意（`uksched`、協調/横取り） |
| HermiTux | 無改造ELFのsyscall命令をトラップ、または書き換え。muslの差し替えも可 | バイナリの静的解析で必要なsyscallを選びリンク | なし（fork非対応、`clone(CLONE_VM)` のスレッドのみ） | 記載なし |
| OSv | カーネル内の動的リンカがglibc ABIのシンボルをカーネル関数に解決 | なし（モノリシック） | 単一プロセス（fork/exec非対応） | 横取り（tickless、CPUごとのキュー） |
| Lupine Linux | KML（全プロセスを特権モードで実行）。muslの `syscall` 命令を `call` に置換 | Kconfigのみ。リンク時の除去なし | Linuxのプロセスを維持 | Linux |
| UKL | glibcの `INLINE_SYSCALL` 等をLinuxの関数呼び出しに置換し、カーネルと静的リンク | Kconfigのみ（LTOは将来課題） | Linuxのプロセスを維持 | Linux |

二つの流れがある。Unikraft・HermiTux・OSvは「プロセスを持たない（または任意の部品にする）」側、Lupine・UKLは「Linuxの互換性を保つためプロセスを残す」側である。リンク時に使わない部分を落とすことを中心に据えているのはUnikraftとHermiTuxで、Scarletの目的に近いのはこちらである。

### 12.2 Unikraftのsyscall接続とリンク時の除去

- muslのパッチで `__syscall(...)` と `__syscall_cp(...)` をどちらも `uk_syscall_r_static(...)` に置き換える（lib-musl `patches/0005`）。番号はプリプロセッサで関数名に連結され、定数番号はハンドラの直接呼び出しになる。スレッドのキャンセルはsyscall中では非対応とし、`_cp` も同じ静的な呼び出しにしている。
- 番号が実行時に決まる経路（`uk_syscall_r()`、`__syscall_cp_c` の一部）は、生成された `switch` を通る。この `switch` には「提供されるsyscall」だけが並び、その一覧はKconfigで有効にしたライブラリが `UK_PROVIDED_SYSCALLS` に登録したものから作られる。実行時経路をリンクすると一覧の全ハンドラが残るが、一覧そのものを構成で絞っている。
- 提供しないsyscallは番号ごとに `-ENOSYS` のスタブになる。アプリが呼ぶsyscallの42〜60%はスタブか偽の応答で足りるという測定がある（Unikraft ;login: 記事 pp.5–6）。
- DCE+LTOで、hello 256.7 KB→192.7 KB、nginx 1.6 MB→832.8 KB（論文 Fig. 8, p.10）。
- syscall 1回のコスト: Linux 222サイクル、Unikraftの実行時変換付き84サイクル、関数呼び出し4サイクル（論文 Table 1, p.6）。
- TLSはmuslの `__set_thread_area` をCで置き換え、アーキテクチャ別の `uk_lcpu_tlsp_set` を呼ぶ。
- 2025年に `posix-process` が3段階（単一スレッドの最小限、単一プロセス＋スレッド、複数プロセス）になった。forkは提供せず、`vfork`/`posix_spawn` と `execve` を使う。シグナルも任意の部品である。

### 12.3 HermiTuxの命令書き換え

- `syscall`（2バイト）と後続の命令を `jmp`（5バイト）で上書きし、飛び先で番号に対応するカーネル関数を直接呼んでから、上書きした命令を実行して戻る（p.7）。
- 番号が静的に分かる箇所しか書き換えられない（Dyninstで `%rax` を逆方向に解析、p.8）。シンボルが残った静的バイナリに限る。
- muslの差し替えでは、syscallマクロを番号で引く関数ポインタ表の呼び出しに書き換える（Coccinelleで80行未満、呼び出し箇所の97.5%をカバー、p.8）。
- 速さはトラップ処理に対し、書き換えが2.3倍、muslの差し替えが5.7倍（Fig. 10, p.12）。

### 12.4 Scarletへの示唆

- **プロセスは必須にしない。** Unikraftでは、プロセス・fdテーブル・スケジューラ・シグナルはいずれも任意の部品で、使う構成のときだけ入る。第11章の実装は、待機系を動かすためにTask・スケジューラ・タイマー・タスクVMを常にリンクしており（`.text` 約+191 KB）、この方向と逆である。
- **ScarletのLinuxハンドラはTaskに強く依存している。**`mytask()`、handle table、`vm_manager`、シグナルを前提にしている。プロセスを任意にするには、ハンドラが必要とする文脈（fd表、アドレス空間、待機）を部品として分ける必要がある。
- **実行時番号の経路は「提供するsyscall」を構成で絞る。**`syscall_table!` の直接入口一覧はUnikraftの提供一覧に当たる。今は固定の一覧なので、アプリごとに選べるようにすれば、`syscall()` 等を使っても残るハンドラを制限できる。
- **libcは定数番号を直接呼び出しに畳む。** `__syscall_cp` も静的な呼び出しにする（キャンセル非対応）点はUnikraftと同じ方針でよい。
- **バイナリ互換は副次的な経路。** UnikraftもHermiTuxも持つが、コストと制約（x86のみ、非stripped限定など）がある。

### 12.5 出典

- Unikraft: Kuenzer et al., "Unikraft: Fast, Specialized Unikernels the Easy Way", EuroSys 2021（arXiv 2104.12721）。Jung et al., "Unikraft and the Coming of Age of Unikernels", USENIX ;login: 2021。<https://unikraft.org/docs/internals/syscall-shim>、<https://unikraft.org/docs/concepts/compatibility>、<https://unikraft.org/blog/2025-05-15-multiprocess>。ソース: `unikraft/lib/syscall_shim/include/uk/syscall.h`、`uk_syscall_r.awk`、`syscall_stubs.awk`、`lib-musl/patches/0005,0007,0008`、`lib-musl/__set_thread_area.c`（いずれも staging ブランチ）。
- HermiTux: Olivier et al., "A Binary-Compatible Unikernel", VEE 2019。
- OSv: Kivity et al., "OSv—Optimizing the Operating System for Virtual Machines", USENIX ATC 2014。
- Lupine: Kuo et al., "A Linux in Unikernel Clothing", EuroSys 2020。
- UKL: Raza et al., "Unikernel Linux (UKL)", EuroSys 2023（arXiv 2206.00789）。

## 13. 部品への分解（2026-12-16 続き）

スケジューラを含む各機能を、使う構成のときだけリンクされる部品に分ける。判定は実行ではなくリンク結果で行う（`lld --why-live` で参照元をたどる）。

### 13.1 スケジューラを任意にした

- cfg `scheduler` を `kernel/build.rs` が出す。`unikernel` のときは `unikernel-scheduler` を選んだ場合だけ立ち、通常のカーネルでは常に立つ。意味は「タスクが複数ありうる」で、待機・割り込み・リソースグループなど、タスクが複数あって初めて意味を持つものをまとめてこの部品に属させる（2026-12-16 決定）。複数タスクに属するものは機能ごとに分けた feature にはしない（端末は複数タスクとは別の部品として13.8で分けた）。単一文脈でも意味のあるシグナル（`raise`、`SIGALRM`、`SIGSEGV` のハンドラ）は、必要になれば独立した部品にする。
- **待機の部品 `sync/park.rs`**: `Mutex`・`RwMutex`・`Waker` がスケジューラを呼ぶ箇所をここに集めた。呼び出し元の特定、タスクの検索、ブロック、起床の各操作を、スケジューラありとなしで実装する。なしの場合、実行文脈は1つしかないので、待つことは部品の不足でありpanicする。起こす相手はいない。
- **スケジューラなしの起動**: アプリのTaskを1つだけ作り（id・スレッドグループ・名前空間は1）、BSPのブートスタック（64 KiB）の上で直接呼ぶ。割り込みが禁止されていることは呼ぶ前に `assert!` で確かめる。`Task::init()` は呼ばない。ただし `Task::new` は今もカーネル文脈（カーネルスタック）を確保しており、使われないまま残る。Taskそのものも暫定で、最小限の文脈に置き換えるかは未決（13.9）。
- **待つsyscallはスケジューラの部品に属する**: `syscall_table!` の合成入口に `#[cfg(scheduler)]` を付けると、なしの構成ではハンドラを参照しない `-ENOSYS` の入口になる。対象は `nanosleep`, `clock_nanosleep`, `futex`, `sched_yield`, `ppoll`, `pselect6`, `eventfd2`, `epoll_*`, `timerfd_*`, `pipe2`（読み手が待つオブジェクトを作るもの）。
- **割り込みの入口**: 割り込みはスケジューラを動かすことと待ち手を起こすことにしか使っていない。スケジューラなしでは割り込みを許可しないので、RISC-VとAArch64の入口を `interrupt_disabled.rs` に差し替え、受けたらpanicする。既存の `socket_disabled.rs` と同じ形である。
  - これは暫定である。「スケジューラなし」が「割り込みなし」と結び付くため、この構成では割り込みで動くドライバを作れない。割り込みの部品を分けるときは、入口全体ではなく、ハンドラの中のスケジューラ呼び出しを部品の境界にする。

### 13.2 検証

| 対象 | 結果 |
| --- | --- |
| `c-hello`（スケジューラあり、既定） | 53項目成功 |
| `c-hello --no-default-features`（なし） | 24項目成功。待つsyscallが、型付きの入口でも `syscall()` の番号経由でも `-ENOSYS` になること、`read(0)` が待たずに `-EIO` になることを含む |
| `write-exit`（`write` と `exit_group` だけのアプリ） | 成功 |
| 通常構成のRISC-Vカーネルテスト | 2183件すべて成功 |
| `cargo check`（RISC-V・AArch64 × 通常／`unikernel`／`unikernel,abi-linux`／`unikernel-scheduler,abi-linux`） | すべてエラーなし |

AArch64は `cargo check` だけで、実行していない。スケジューラなしの像に、待つsyscallのハンドラ（`sys_nanosleep`, `sys_futex`, `sys_pipe2`, `sys_ppoll`, `sys_epoll_*` など）と `schedule` が無いことを `llvm-nm` で確認した。`Waker` の待機処理は端末やログの読み出しから参照されて残るが、呼ばれると `park` がpanicする。

### 13.3 サイズ（opt-level 3、`.text`、バイト）

| 構成 | `.text` |
| --- | ---: |
| `write-exit`、第11章の設計 | 582,390 |
| `write-exit`、第10章時点のスケジューラなし試作 | 528,516 |
| `write-exit`、スケジューラを任意にした後 | 391,988 |
| `write-exit`、端末の判定とTaskの破棄の後 | 279,346 |
| `write-exit`、リソースグループの後 | 267,082 |
| `c-hello`、スケジューラなし（`syscall()` の確認を足す前） | 491,150 |
| `c-hello`、スケジューラなし（`syscall()` の確認あり） | 651,476 |
| `c-hello`、スケジューラあり | 771,698 |

- 今回の減少の大半は割り込みの入口によるもので、`schedule` を参照していた最後の経路だった（548,840 → 391,988）。第10章の試作もスケジューラのコードを約90 KB含んでいた。
- 番号を実行時に渡す `syscall()` を1回使うだけで約160 KB増えた。表のハンドラがすべて残るためで、13.9でこの入口自体を消した。

### 13.4 端末の判定からTTYを外した

コンソールはもともと端末ではない単純なストリーム（`direct.rs` の `DirectConsoleFile`）だった。それでも `write` は、`O_NONBLOCK` の扱いを決めるために「端末かどうか」を調べる。その判定関数が、判定のついでに端末のデバイスを `Arc<dyn Device>` として取り出していたため、`TtyDevice` のvtable全体と、そこから参照される `EventManager` がリンクされていた。

判定はオブジェクトの種類だけを見るように直した（`abi/linux/device/tty.rs` の `is_tty_kernel_object`・`is_tty_or_pty_kernel_object`）。結果は変わらない。`write-exit` の `.text` は 391,988 → 296,570、`ipc::event` は約32 KB → ほぼ0になった。

### 13.5 残っている参照

さらに次の2つをスケジューラ側に寄せ、`write-exit` からスケジューラのコードは無くなった（残る418バイトは、ほかの関数と同じ機械語を共有した別名だけ）。`.text` は 279,346。

- **Taskの破棄**: スケジューラの記録の解放と親からの切り離しを `Task::leave_scheduler` にまとめ、`cfg(scheduler)` にした。スケジューラなしではタスクは1つで、親も記録も無い。
- **メモリ逼迫の通知**: 回収の開始と終了をスケジューラに伝える処理を `mem/pressure.rs` の `scheduler_state_change` にまとめた。スケジューラなしでは何もしない型を返す。

`start_kernel` から参照されるスケジューラの静的変数（データ）は残る。

### 13.6 リソースグループを複数タスクの部品にした

- `task/resource_group_disabled.rs` と `abi/linux/generic/cgroup_disabled.rs` を、`socket_disabled.rs` と同じ形で差し替える。
- タスクはどのグループにも属さず、すべてのCPUで動ける。affinityは記録するが、実行中のCPUを含まないマスクは拒否する（移せる先がない）。2つ目のタスクを作るための `fork_with_affinity`・`thread_with_affinity` は失敗する。
- `ResourceGroup` は値を持たない型にした。ハンドル表の `KernelObject::ResourceGroup(_)` の分岐はそのまま型検査を通り、到達しない。
- ネイティブのグループ用syscallは、グループが無いときと同じ失敗値（`usize::MAX`）を返す。cgroupのマウントは `ENODEV`（cgroupを持たないLinuxと同じ）。
- `write-exit` の `.text` は 279,346 → 267,082。

### 13.7 アプリをpidで指せるようにした

アプリは `Kernel` 型のタスクとして作られるが、Linuxハンドラなどは「`User` 型か」で「アプリ（プロセス）か」を判定していた。そのため `sched_getaffinity(0, …)` のように、pidで自分を指す呼び出しが両構成で `ESRCH` になっていた。

- **アプリかどうかを型から分けた**: `Task::is_application()` を追加した。`User` 型のタスクと、unikernelのリンク済みアプリ（`unikernel::is_application_task`、タスクidで識別）が該当する。`TaskType` は特権の種類だけを表す。pidの解決、シグナルの宛先、プロセススコープ、マウント名前空間、cgroupの9か所を置き換えた。
- **タスクの検索をタスクの部品へ移した**: `get_task_by_id` の本体を `task` モジュールに置き、スケジューラありではタスクプール、なしでは唯一のタスクを返す。約360の呼び出し元は `sched::scheduler::get_task_by_id` の再エクスポートを通るので変更していない。
- **CPUのオンライン化を分けた**: 「CPUがオンラインである」ことはスケジューラの事情ではないので、ビットを立てるだけの `mark_cpu_online` を切り出した。スケジューラなしの起動はこれで自分のCPUをオンラインにする。スケジューラの `register_online_cpu` はこれにメモリ逼迫の記録を加えたもの。
- `c-hello` に `sched_getaffinity(0, …)` の確認を足した（スケジューラありで54項目、なしで25項目）。`write-exit` は 267,488。
- **見送り**: `Task::new` は使われないカーネルスタック（64 KiB、コードは約1.5 KB）を今も確保する。確保を遅らせるには3つの `context.rs` と、`init()` を通らないcloneの経路を変える必要があり、効果に見合わないので記録だけにした。

ほかに大きいもの（コード、バイト）: `vm::manager` 約24,000、`fs::vfs_v2` 約15,000、`task` 約12,000、`sync::waker` 約9,700。

### 13.8 端末を部品にした

予定していた「グループ終了・シグナル・イベント購読を複数タスクの部品に寄せる」は、先に量を測ってやめた。

| 像 | シグナル | イベント | グループ終了 | 端末 |
|---|---:|---:|---:|---:|
| write-exit | 約5 KB | 約2 KB | 216 B | — |
| c-hello（スケジューラなし） | 11.7 KB | 32.8 KB | 216 B | 28.8 KB |

- 寄せても write-exit で減るのは約7 KB。シグナルの入口（`rt_sigaction` など）は1タスクでも意味がある（`raise`、`SIGALRM`、`SIGSEGV` のハンドラ）ので、複数タスクの部品にすると使えなくなる。
- c-hello のイベント配送と端末の大半は、`ioctl` → Linuxの端末ioctl → `TtyDevice` への型変換 → 入力処理 → ジョブ制御（フォアグラウンドへの通知） → イベント配送、という経路で入っていた。像は端末を一つも作らないのに、`ioctl` を提供するだけでこれがリンクされる。`ioctl` は musl の `isatty` も使うので外せない。

そこで端末を部品にした。

- **cfg `terminal`**: 「オブジェクトが端末でありうる」。unikernelでは機能 `unikernel-terminal` で選ぶ。端末を読むと入力を待つので、`unikernel-scheduler` を含む。通常のカーネルでは常に有効。
- **`abi/linux/device/tty_disabled.rs`**: 部品なしの双子。端末のioctlは `ENOTTY`、制御端末はなし、openの端末検査は通す。
- **BSPの機能 `terminal`**、c-hello の機能 `terminal`。c-hello に `ioctl(1, TIOCGWINSZ)` が `-ENOTTY` になる確認（`isatty` が偽）を足した。コンソールは端末ではないので、部品ありでも同じ結果になる。

| 像 | 前 | 後 |
|---|---:|---:|
| c-hello（スケジューラなし） | 634,452 | 537,196 |
| c-hello（スケジューラあり） | 771,924 | 717,074 |
| c-hello（端末あり） | — | 772,000 |
| write-exit | 267,488 | 265,936 |

（後の値は `isatty` の確認を足した後に測った。）端末ありの像は以前のスケジューラありとほぼ同じ大きさで、差の約55 KBが端末の部品にあたる。

- `isatty` の確認は、部品の有無で結果が変わらない（コンソールは端末ではない）。部品そのものを試す確認ではなく、部品なしで `ioctl` が正しく `ENOTTY` を返すことの確認である。部品なしの双子 `tty_disabled.rs` を実行で通るのはこの確認だけで、カーネルのテスト（通常構成）は双子を通らない。
- 今の作りは手動の切り替え（feature）と双子である。端末を作る像で部品を選び忘れると、リンク時には分からず、実行時に `ENOTTY` と制御端末なしになる。逆に端末を作らない像で部品を選ぶと、動かないコードが約55 KB入る。代わりに、`ioctl` が型変換ではなくオブジェクト自身に端末かを尋ねる作りにすれば、端末を作る像にだけ端末のコードが入る。この違いを踏まえ、切り替えと双子のままにすると決めた（2026-12-16）。

### 13.9 番号で引く入口を消した

アプリやlibcは、syscallを型付きの入口の名前で呼ぶ。番号を実行時に受け取って表を引く入口があると、1回使うだけで表のハンドラがすべてリンクされる（端末を部品にした後の測定で、write-exit に1回足すと 265,936 → 531,554）。名前で呼ぶ形だけにすれば、像にはアプリが呼ぶハンドラだけが入る。

- 消したもの: Linuxの `syscall()`（`syscall_table!` の生成物）、`scarlet_unikernel_linux_syscall`、`unikernel::linux::syscall`、旧来のネイティブABI向けの `scarlet_unikernel_syscall` / `scarlet_unikernel_syscall_u64` と、その番号表（呼び出し元はなかった）。
- 残したもの: `syscall_const::<N>`。番号はconstジェネリックで、単相化の時点で型付きの呼び出しに畳まれる。実行時の表は作らない。
- syscall例外（RISC-Vの `ecall`、AArch64の `svc`）は、以前から両アーキでpanicし、ディスパッチャはリンクされない。
- `hello.c` から番号経由で `-ENOSYS` を確かめていた1項目を外した（スケジューラなしで25項目）。

| 像 | 前 | 後 |
|---|---:|---:|
| c-hello（スケジューラなし） | 537,196 | 362,954 |
| c-hello（スケジューラあり） | 717,074 | 716,946 |
| c-hello（端末あり） | 772,000 | 771,188 |
| write-exit | 265,936 | 265,980 |

スケジューラなしの c-hello が大きく減ったのは、番号経由の確認が表全体をリンクしていたため。スケジューラありの c-hello は待つ確認で多くのハンドラを使うので、ほとんど変わらない。

### 13.10 プロジェクトを既存の形に揃え、AArch64を起動した

WIPコミット 3ac649f7e はボード固有部分をカーネルに置いていた（`kernel/src/arch/riscv/boot/qemu_virt.rs` のPLIC・UARTのアドレスと `qemu_virt_entry`）。また、BSPをライブラリにし、アプリを `projects/<board>/apps/` に別crateとして置いていた。これは既存のプロジェクトの形（BSPが `scarlet` バイナリ、`cargo scarlet build/run`、カーネルの選択は `scarlet.toml`）に反するので、次のように直した。

- カーネルには起動プロトコルだけを残した。RISC-VのLinux起動は `arch/riscv/boot/linux/` にまとめ、プロトコルとしてXLENに依らない部分（FDTの検査と複写、メモリの読み取り、`BootInfo` の公開）を `linux/mod.rs` に、XLENで違う部分を `linux/rv32/`（Sv32で仮想ベースに載せ、副ハートをSBI HSMで起こす。既存）と `linux/rv64.rs`（物理アドレスにリンクし、恒等の直接写像で入る。自前のブートスタックを持ち、ボード固有の定数は持たない）に分けた。AArch64は既存の `arch/aarch64/boot/linux.rs`（`_head`）をそのまま使う。
- ターゲット仕様はボードを名乗らない。リンカスクリプトを持たない `riscv64gc-unknown-none-elf-linux-boot.json` と `aarch64-unknown-none-elf-linux-boot.json` を使い、各BSPの `build.rs` が自分の `lds/` を `-T` で渡す（RV32 SBIプロジェクトと同じ形）。
- ボード（リンカスクリプト、割り込み・タイマー制御器の登録、MMIOアドレス）とアプリは各プロジェクトのBSPに置いた。プロジェクトはアプリ×ボードごとに1つ。
  - `projects/riscv64-qemu-virt-unikernel-hello`、`projects/aarch64-qemu-virt-unikernel-hello`: Cのチェック（`hello.c`）。
  - `projects/riscv64-qemu-virt-unikernel-minimal`、`projects/aarch64-qemu-virt-unikernel-minimal`: `write` と `exit_group` だけ。
- 部品は `scarlet.toml` のfeature表で選ぶ。切り替えは `scarlet.local.toml` の `[bsp.kernel.features]` で上書きする。
- `hello.c` はスケジューラ部品の有無をビルド時の定義ではなく実行時に判定する（`nanosleep` が `-ENOSYS` を返すか）。
- `kernel/lds/riscv64_qemu_virt.ld` はWIP前の内容に戻した。実際に使うスクリプトは各BSPの `lds/` にある。
- WIPが入れたRISC-Vの早期コンソールのNS16550切り替えは使う側がなくなったので戻した。`direct.rs` のsyscall番号の定数も使う側がテストだけだったので消した。

AArch64で見つかって直したもの:

- GICv2ドライバ: CPUが1つのGIC（`-smp 1`、`GICD_TYPER.CPUNumber` が0）では `ITARGETSR` がRAZなので、初期化がエラーになりGICが有効にならなかった（タイマー割り込みが保留のまま `nanosleep` が戻らない）。単一CPUのGICではCPUインターフェイスは1つなので、そのマスクを1とした。既存のAArch64のQEMU実行はすべてGICv3（`gic-version=3`）なので、GICv2のこの場合は通っていなかった。
- `cargo scarlet` が付けるシンボル表 `.ksym` はアドレス0の割り当て済みセクションなので、平坦なImageにするときは除く（そうしないとImageが1 GBになる）。
- QEMUのFDTは256 KiBを超えるので、`.fdt_reserved` を2 MiBにした。
- DTBは平坦なImageなら `x0` で届く（確認済み）。

結果（release、`.text`、バイト）:

| プロジェクト | 構成 | チェック | `.text` |
|---|---|---|---|
| RISC-V hello | スケジューラあり | 55 ok | 672,860 |
| RISC-V hello | スケジューラなし | 25 ok | 338,626 |
| RISC-V hello | 端末あり | 55 ok | 732,728 |
| RISC-V minimal | 部品なし | ok | 235,612 |
| AArch64 hello | スケジューラあり | 55 ok | 820,432 |
| AArch64 hello | スケジューラなし | 25 ok | 434,756 |
| AArch64 hello | 端末あり | 55 ok | 875,352 |
| AArch64 minimal | 部品なし | ok | 303,428 |

これまでの数値（13.9まで）はdevプロファイルでdebug assertionsを切ったものなので、この表とは比べられない。devプロファイルのdebug assertionsは約190 KB足す（RISC-V hello 897,404）。

AArch64でもスケジューラ部品なしならスケジューラは入らない。初めはminimalに約106 KB残っていた（570,048）。`lld --why-live` で確かめると、入口はどれもAArch64のアーキ依存コードが「タスクは複数ある」前提で書かれていたことだった。

- Linux起動の入口が副CPUの起動フックを登録していた（`_linux_image_entry_ap` → `start_ap`）。
- `trap_init` がEL0からのトラップの処理関数を無条件に登録していた（RISC-Vはユーザータスクへ切り替えるときに登録する）。
- 電源断に失敗したときの `idle` がスケジューラを回す。
- カーネルとユーザーの例外を同じ `arch_exception_handler` で扱い、EL0の分岐（タスクを終了して `schedule`）がいつも残る。

スケジューラ部品なしは実行文脈が1つでEL0のタスクもないので、副CPUの起動、EL0のトラップ処理、下位ELからのアボートの処理を `cfg(scheduler)` にし、`trap_from_user` を部品の有無と結びつけた。部品なしの `idle` は `wfi` で止まるだけにした（両アーキ）。通常のカーネルは常にスケジューラありなので動きは変わらない。AArch64 minimalは303,428になった。

RISC-Vとの残りの差は部品ではない。共通コードは同じ関数がリンクされ、283 KB対242 KB（RISC-Vの圧縮命令の分）。アーキのページテーブル操作が22.8 KB対10.2 KB、Linux起動の入口が12.7 KB対1.6 KB（AArch64はEL2から降りてページテーブルを自分で組む）、早期コンソールの候補（フレームバッファとQualcommのUARTをFDTから探す）が6 KB。

### 13.11 実物のmuslをつないだ

musl 1.2.5をソースからビルドし、各syscallを `scarlet_unikernel_linux_<名前>` の呼び出しにした（`user/lib/scarlet-unikernel-shim/musl`）。プロジェクトは `projects/{riscv64,aarch64}-qemu-virt-unikernel-musl-hello`。

- 番号はmuslをコンパイルする間だけ存在する。`SYS_write` が展開された番号をマクロで関数名に貼り付け、名前の付いた入口を呼ぶ。定数でない番号はコンパイルできない。該当したのは `syscall()`、取り消し点、`setuid` 系だけで、ソースごと外した。
- カーネルに入口がないsyscallはリンクエラーになり、足りない名前がそのまま出る。
- 浮動小数点は両アーキともソフトフロート。AArch64のmuslはソフトフロートを想定していないので、FP/NEONのアセンブリを外して汎用のC版を使う。ハードフロート化のためのカーネル変更は要らなかった。
- 引数・補助ベクタ・TLSのひな形は `start.c` が用意する。`errno` とスレッドローカル変数は待ちをまたいでも保たれる。
- `.got` はリンカスクリプトで明示する。ないと `__KERNEL_SPACE_END` の後ろに置かれてマップされず、`puts` だけのプログラムが起動時に落ちた。
- 見つかった既存のバグ: `close` が無効なfdに `-1`（EPERM）を返していた。`EBADF` に直した（通常のカーネルにも効く）。

| プログラム | 構成 | RISC-V `.text` | AArch64 `.text` |
|---|---|---|---|
| musl hello | スケジューラあり（20 ok） | 627,440 | 764,592 |
| musl hello | スケジューラなし（18 ok） | 366,134 | 468,024 |
| `puts("hello")` だけ | スケジューラなし | 311,348 | 403,904 |

### 13.12 代用の実行環境を外した

muslで動くようになったので、代用品だった `c/minicrt.c`、Rustの簡易libc（`scarlet-unikernel-shim` クレート）、`write` と `exit_group` だけの `*-unikernel-minimal` プロジェクトを削除した。13.10までの数値と記述はそれらを使った当時のもの。入口を直接調べる `c/hello.c` はmusl上で動かす。

| hello（入口チェック） | RISC-V `.text` | AArch64 `.text` |
|---|---|---|
| スケジューラあり（55 ok） | 684,642 | 832,644 |
| スケジューラなし（25 ok） | 350,408 | 448,804 |
| 端末あり（55 ok） | 744,618 | 887,788 |

### 13.13 待ちをスケジューラから分けた

「待つ」ことと「タスクが複数ある」ことは別なので分けた。スケジューラなしでも `nanosleep`・`futex`・`ppoll`・`epoll`・`timerfd`・`pipe2` などが使える。以下は13.1の「待つsyscallはスケジューラの部品に属する」「割り込みを許可しない」を置き換える。

- **待ち方**: `sync/park.rs` の `block_current` が、起こされるまで `wfi` と割り込みの処理を繰り返す。割り込みはマスクしたままで、`wfi` は保留中の割り込みがあれば戻る。処理はトラップの入口を通さない普通の関数呼び出し（`arch/*/trap/interrupt_polled.rs`）。入口は参照されないので、割り込みの処理は待つプログラムにだけリンクされる。
- **待たないプログラム**: タイマを登録するかデバイスの割り込みを登録した時点から、syscallのたびに保留中の割り込みを処理する。`O_NONBLOCK` の `timerfd` を読み続けるだけでも期限切れが見える。syscallを呼ばずに計算している間は処理されない。
- **ロック**: 持ち主は自分しかいないので、ロックの待ちはこれまでどおりpanicになる。
- **起こす相手がいない待ち**: 期限のない `futex` や、自分だけが書き手のパイプの読み出しは、Linuxと同じく戻らない。
- `futex`・POSIXタイマ・`sched_yield`・カウンタ・タイマのオブジェクトはスケジューラを直接呼んでいたので、`park` を通すようにした。
- 唯一のタスクにもカーネルのメモリマップ（イメージ、直接マップ、ヒープ）を記録する。なかったため、静的変数への `futex` が `EFAULT` になっていた。

`unikernel-scheduler` の意味は「タスクが複数ある」だけになり、helloの既定は「なし」にした。`musl-hello` プロジェクトは `hello` に統合した。1つのプログラムがlibcの確認（`musl/hello.c`）と入口の確認（`c/entries.c`）を続けて行う。

| プログラム | RISC-V `.text` | AArch64 `.text` |
|---|---|---|
| hello（スケジューラなし、76 ok） | 518,906 | 622,604 |
| hello（スケジューラあり、76 ok） | 712,724 | 866,832 |
| hello（端末あり、76 ok） | 772,108 | 925,368 |
| `puts` だけ（スケジューラなし） | 362,730 | 450,248 |

`puts` だけのプログラムは約5万バイト増えた。muslのstdioのロックが `futex` を参照し、`futex` が待ちと割り込みの処理を引き込むため。以前の `futex` は `-ENOSYS` の入口だった。

### 13.14 次の手順

- 取りやめ: 「グループ終了・シグナル・イベント購読を複数タスクの部品に寄せる」（13.8）。
- 取りやめ: 「syscallを部品ごとに持たせ、番号で引く入口を提供する分に絞る」。番号で引く入口自体を消したので不要になった（13.9）。
- 保留: AArch64とRISC-Vの残りの差（早期コンソールの候補など、13.10）。削るにはドライバの細分化が要るので、いったんこのままにする。
- 未決: Taskを単一文脈向けの最小限の文脈に置き換えるか。寄せる対象が小さいと分かったので、置き換えの効果も小さい見込み。

1. muslのプログラムが使えない呼び出しのうち、カーネルに実装があるものを入口の表に足す（`openat` など。VFSの部品化と合わせて決める）。
2. `clone` を入口の表に足すときに、スケジューラの有無を導く。先にアプリをリンクし、`clone` の入口が未解決で残ればスケジューラを有効にする。`cargo scarlet` で行い、`scarlet.toml` の指定は不要にする。
