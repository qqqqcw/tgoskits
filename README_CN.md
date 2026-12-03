<h1 align="center">TGOSKits</h1>

<p align="center">面向操作系统与虚拟化研发的一体化 Rust 工作区</p>

<div align="center">

[![Build & Test](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml/badge.svg)](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml)
[![Nightly Benchmarks](https://img.shields.io/badge/nightly-benchmarks-blueviolet.svg)](https://rcore-os.cn/tgoskits/benchmark/)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

## 1. 简介

TGOSKits 是一个面向操作系统与虚拟化开发的集成仓库，汇聚 ArceOS、StarryOS、Axvisor 以及共享组件、平台适配和驱动生态。仓库通过统一的 `cargo xtask` 入口组织构建、运行、调试和测试流程，适合进行组件级开发、跨系统联调和系统级验证。

项目网站：[https://rcore-os.cn/tgoskits/](https://rcore-os.cn/tgoskits/)。如果想先理解项目定位和系统关系，请从 [TGOSKits 文档](https://rcore-os.cn/tgoskits/docs/introduction) 开始。

## 2. 仓库

TGOSKits 仓库通过 Git Subtree 汇入多个独立子项目，并在根目录提供统一的构建、运行、测试和文档入口。主要目录如下：

```text
tgoskits/
├── apps/                      # ArceOS 与 StarryOS 应用包
├── benchmarks/                # 基准测试与报告
├── bootloader/                # UEFI 与平台引导程序
├── components/                # 可复用组件 crate
├── container/                 # CI 与开发容器镜像
├── drivers/                   # 可复用驱动与驱动子系统
├── fs/                        # 文件系统 crate
├── memory/                    # 内存管理 crate
├── net/                       # 网络 crate
├── os/
│   ├── arceos/                # ArceOS 模块化内核
│   ├── StarryOS/              # StarryOS Linux 兼容 OS
│   └── axvisor/               # Axvisor Type-I Hypervisor
├── platforms/                 # 平台与板卡适配 crate
├── nixos-tests/               # NixOS 集成测试
├── test-suit/                 # 系统级测试用例
├── tools/                     # 仓库与开发工具
├── virtualization/            # 虚拟化支持 crate
├── xtask/                     # 根目录统一命令入口
├── scripts/                   # 仓库维护、测试和同步脚本
└── docs/                      # Docusaurus 文档站点
```

更多关于 subtree 同步、组件分层和开发约定的说明，请参考 [仓库结构与协作方式](https://rcore-os.cn/tgoskits/docs/contributing/repo) 和 [架构设计概览](https://rcore-os.cn/tgoskits/docs/architecture/overview)。

## 3. 快速体验

### 3.1 环境配置

首次体验推荐使用项目容器镜像。镜像内已经包含 Rust 工具链、QEMU 和常用交叉编译依赖，与 CI 环境保持一致：

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits

docker pull ghcr.io/rcore-os/tgoskits-container:latest
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

如果不使用容器，请至少准备 Rust、基础构建工具和常用 QEMU。推荐使用与容器和 CI 一致的 QEMU 11.1.1；发行版自带 QEMU 可用于快速体验，但如果遇到架构缺失或运行差异，请优先切换到容器环境：

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
sudo apt update
sudo apt install -y cmake make ninja-build pkg-config
sudo apt install -y qemu-system-arm qemu-system-riscv64 qemu-system-x86
cargo install cargo-binutils
```

完整环境说明见 [快速开始总览](https://rcore-os.cn/tgoskits/docs/quickstart/overview) 和 [CI 与容器镜像](https://rcore-os.cn/tgoskits/docs/build/ci)。

### 3.2 QEMU 验证

先确认常用 QEMU 命令可用，并尽量与容器和 CI 使用的 QEMU 11.1.1 对齐：

```bash
qemu-system-riscv64 --version
qemu-system-aarch64 --version
qemu-system-x86_64 --version
qemu-system-loongarch64 --version
```

随后可以用统一的 `cargo xtask` 入口快速运行三个系统路径：

```bash
# ArceOS: 运行 Hello World
cargo xtask arceos qemu --package arceos-helloworld --arch aarch64

# StarryOS: 首次运行前准备 rootfs
cargo xtask starry rootfs --arch aarch64
cargo xtask starry qemu --arch aarch64

# Axvisor: 运行 Hypervisor QEMU 场景
cargo xtask axvisor qemu --arch aarch64
```

如果只想先跑通一个最短路径，建议从 ArceOS Hello World 开始。更多系统、架构组合和 QEMU 参数说明见 [快速开始总览](https://rcore-os.cn/tgoskits/docs/quickstart/overview) 和 [命令索引](https://rcore-os.cn/tgoskits/docs/build/commands)。

## 4. 贡献

欢迎通过 Issue 和 Pull Request 参与 TGOSKits，贡献时请遵循以下规则：

1. 认领已纳入当季计划的 Issue，并在 `Assignees` 中设置实际负责人。
2. 基于 `dev` 开发，每个 PR 关联一个执行 Issue；未关联 Issue 的 PR 不予处理。
3. PR 正文包含“当前问题、修改方案、测试验证”，当前问题可以适当引用 Issue 内容。
4. 按改动范围完成必要验证，在 PR 中记录实际结果和未验证范围。

季度规划、Issue 拆分、检查命令和稳定版本发布的完整要求见[贡献指南](./docs/community/contributing.md)。

## 5. 许可证

TGOSKits 仓库整体采用 [Apache-2.0](./LICENSE) 许可证。部分 subtree 组件可能包含自己的许可证文件；如有差异，以组件目录中的许可证文件为准。

## 6. UDP 接收缓冲区按套接字生效

当前分支在基线 `ee5248cdf` 上修复了 `ax-net` 普通 IPv4 UDP 套接字 `SO_RCVBUF` 设置无效且恒读回 `64 KiB` 的问题，使每个套接字可以独立调整并读回有效接收容量。更完整的架构图与源码锚点说明见 [UDP 接收缓冲区设计与验证报告](./docs/design/ax-net-udp-so-rcvbuf.md)。

### 6.1 复现命令

验证分为 Linux 回环对照与 `ax-net` 宿主单测两部分，先通过 Linux `AF_INET` / `SOCK_DGRAM` 回环套接字确认 `SO_RCVBUF` 读回与缩容语义，再运行 `ax-net` 的宿主回归测试与库目标静态检查。

Linux 回环对照命令（向 `8 KiB` 与 `128 KiB` 两档套接字分别发送同一批 `100` 个 `1024` 字节带序号报文，总有效载荷 `102,400` 字节，发送结束后再开始读取，并测试队列积压 `100` 包后缩容至 `8 KiB`）：

```sh
python3 -c '
import socket, struct, time

def run_batch(rx, count=100, size=1024):
    tx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for i in range(count):
        tx.sendto(struct.pack("!I", i) + bytes([i & 0xFF]) * (size - 4), rx.getsockname())
    tx.close()
    time.sleep(0.05)

def drain(rx):
    seqs, total = [], 0
    while True:
        try:
            d = rx.recv(65535)
        except BlockingIOError:
            break
        seqs.append(struct.unpack("!I", d[:4])[0])
        total += len(d)
    return seqs, total

for req in (8192, 131072):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, req)
    s.setblocking(False); s.bind(("127.0.0.1", 0))
    run_batch(s)
    seqs, total = drain(s)
    print(req, s.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF), len(seqs), total)
    if req == 131072:
        run_batch(s)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8192)
        q_seqs, q_total = drain(s)
        run_batch(s)
        r_seqs, r_total = drain(s)
        print("shrink:", s.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF), len(q_seqs), q_total, len(r_seqs), r_total)
    s.close()
'
```

`ax-net` 宿主全部单测、标准库集成测试与静态检查命令如下：

```sh
cargo test --locked -p ax-net --features host-test --lib
cargo test --locked -p ax-net --features host-test --test std
cargo clippy --locked -p ax-net --no-deps -- -D warnings
```

### 6.2 测试结果

Linux 本机回环对照（`rmem_default = 212992`、`rmem_max = 4194304`）与 `ax-net` 修改前后在同一批 `100 × 1024 B = 102,400 B` 带序号报文下的实测对比如下。

| 测试对象与场景 | 请求 `SO_RCVBUF` | `getsockopt` 读回值 | 发送后实收报文数 | 实收总载荷 |
| --- | ---: | ---: | ---: | ---: |
| Linux 回环 — 小档 | 8192 | 16384 | 9（序号 `0..8`） | 9,216 B |
| Linux 回环 — 大档 | 131072 | 262144 | 100（序号 `0..99`） | 102,400 B |
| Linux 回环 — 100 包入队后缩容至小档 | 131072 → 8192 | 16384 | 原队列 100 / 重发 9 | 102,400 B / 9,216 B |
| ChenlongOS 修改前（`ee5248cdf`） | 8192 或 131072 | 均返回 65536 | 固定 64 KiB 限制 | 无法超 64 KiB |
| ChenlongOS 修改后 — 小档 | 8192 | 16384 | 14（序号 `0..13`） | 14,336 B |
| ChenlongOS 修改后 — 大档 | 131072 | 262144 | 100（序号 `0..99`） | 102,400 B |
| ChenlongOS 修改后 — 100 包入队后缩容至小档 | 131072 → 8192 | 16384 | 原队列 100 / 重发 14 | 102,400 B / 14,336 B |

修改后 `ax-net` 的全部验证项均已通过：

- `cargo test --locked -p ax-net --features host-test --lib`：`174 passed, 0 failed, 0 ignored`（含新增的 5 项 UDP `SO_RCVBUF` 单元与宿主内存网卡回归测试，覆盖 `8 KiB` / `128 KiB` 独立容量、大于 `64 KiB` 突发排队、0 字节报文防溢出、`MSG_PEEK` / `MSG_TRUNC`、已连接过滤以及缩容后先原序读出已排队报文再按小档限额接收）。
- `cargo test --locked -p ax-net --features host-test --test std`：`3 passed, 0 failed`。
- `cargo clippy --locked -p ax-net --no-deps -- -D warnings`：通过（0 警告）；仅 `cargo xtask clippy --package ax-net` 在测试目标中命中未修改文件 `net/ax-net/src/router.rs` 第 2583 行的历史 `collapsible_if` 提示，`cargo xtask clippy --package starry-kernel` 因本机缺少 `aarch64` 交叉 `gcc` 而未完成交叉检查。

### 6.3 实现说明

原先导致 `setsockopt(SO_RCVBUF)` 返回成功却始终读回 `64 KiB` 的原因有两处：一是 [net/ax-net/src/udp.rs](./net/ax-net/src/udp.rs) 中的 `UdpSocket::set_option_inner()` 先调用 `self.general.set_option_inner(option)?`，而 [net/ax-net/src/general.rs](./net/ax-net/src/general.rs) 第 280–282 行的 `GeneralOptions::set_option_inner()` 对 `O::SendBuffer(_) | O::ReceiveBuffer(_)` 执行空操作并直接返回 `Ok(true)`；二是 `UdpSocket::new()` 为底层 `smoltcp::socket::udp::Socket` 分配了固定大小的 `UDP_RX_BUF_LEN`（`64 KiB`）环形缓冲区，且原 `UdpSocket::get_option_inner()` 对 `O::ReceiveBuffer` 直接返回常量 `UDP_RX_BUF_LEN`。

新实现为每个 `UdpSocket` 引入独立计费队列 `UdpRxQueue` 并由 [net/ax-net/src/wrapper.rs](./net/ax-net/src/wrapper.rs) 与 [net/ax-net/src/service.rs](./net/ax-net/src/service.rs) 协同排空暂存区，具体机制如下：

1. **按套接字容量换算与内存记账**：`UdpSocket::set_option_inner()` 在委托 `GeneralOptions` 之前优先拦截 `O::ReceiveBuffer`，通过 `effective_rcvbuf_capacity()` 对齐 Linux 规则计算有效容量 `requested.min(UDP_RX_BUF_MAX).saturating_mul(2).max(UDP_RX_BUF_MIN)`（其中 `UDP_RX_BUF_MIN = 2304`、`UDP_RX_BUF_MAX = 4 MiB`，未显式设置时默认保持 `UDP_RX_BUF_LEN = 64 KiB`）。每个入队报文按 `payload.len() + UDP_RX_PACKET_OVERHEAD`（`128` 字节）计入 `used_bytes`，在 `used_bytes + cost <= capacity`（或队列为空且单包载荷 `<= capacity`）时以紧凑 `Box<[u8]>` 存入 `VecDeque`，否则直接丢弃，既防止 `0` 字节 UDP 报文泛洪耗尽内存，又兼容默认 `64 KiB` 套接字接收最大 `65507` 字节 IPv4 UDP 报文。
2. **逐包排空 smoltcp 暂存环**：底层 `smol::Socket` 的 `64 KiB` 缓冲仅作协议栈逐包暂存。`Service::poll_iface_and_drain_udp()` 使用 `poll_ingress_single()` 逐个处理入口报文，并在每包处理后立即调用 `SocketSetWrapper::drain_udp_rx_from_sockets()` 将报文转入各套接字独立的 `UdpRxQueue`（`UdpSocket::try_recv()` 与 `UdpSocket::poll()` 也会兜底排空），从而让大档套接字一次排队的有效载荷突破原有 `64 KiB` 限制。
3. **缩容时的已排队报文处理**：调用 `UdpRxQueue::set_capacity()` 从大档调至小档时，只更新 `capacity` 上限而不丢弃或截断已在 `queue` 中排队的报文，也不改动当前 `used_bytes`。在队列积压仍超过新上限期间，新到达的报文会在 `try_push()` 中被拒绝丢弃；应用继续通过 `try_recv()` 按原 FIFO 顺序与原内容读出此前已入队的报文并逐包扣减 `used_bytes`，待队列排空后，后续新报文即按新的小档容量生效。
