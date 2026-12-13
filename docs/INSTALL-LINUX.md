# Linux 安装

在 [正式发布页](https://github.com/L1nkkkk/CrossAgents-releases/releases/latest) 下载与 `uname -m` 一致的文件。Intel 和 AMD 64 位机器选 `x86_64`，64 位 ARM 机器选 `aarch64`。构建环境为 Ubuntu 22.04，未覆盖 Alpine 和 32 位系统。桌面与 CLI 使用桌面版本号，独立 Hub 使用 Hub 版本号。

可将同一版本的 `linux-SHA256SUMS` 放在下载目录，执行 `sha256sum --ignore-missing -c linux-SHA256SUMS` 并核对所选文件。

## 桌面

在只含一个所选版本的目录里，按格式选择一种方式。

- Debian / Ubuntu 用 `sudo apt install ./CrossAgents-*-linux-$(uname -m).deb`。
- AppImage 用 `chmod +x CrossAgents-*-linux-$(uname -m).AppImage`，再运行该文件。系统需要支持 FUSE，或使用 `--appimage-extract-and-run` 参数。

保存远程配对凭据需要可用且已解锁的 Secret Service，例如 GNOME Keyring。应用内更新会按架构和安装格式选择签名包。

## 无桌面服务器

下载 `crossagents-cli-<桌面版本>-linux-<架构>.tar.gz`。它包含 CLI、Hub、连接助手和两个 systemd 用户服务模板。以下示例适用于首次安装，升级前先停止对应服务。

```bash
mkdir -p ~/.local/bin ~/.config/systemd/user
tar xzf crossagents-cli-*-linux-$(uname -m).tar.gz
install -m 755 crossagents crossagents-hub crossagents-link ~/.local/bin/
install -m 644 crossagents-{hub,node}.service ~/.config/systemd/user/
systemctl --user daemon-reload
```

**作为中心**，运行 `systemctl --user enable --now crossagents-hub`。仅需前台 Hub 时也可以单独下载 `crossagents-hub-<Hub版本>-linux-<架构>`，赋予可执行权限后带 `hub run` 参数启动。

**作为执行节点**，先在中心创建节点设备令牌。用当前用户创建权限为 600 的 `~/.config/crossagents/node.env`，填入以下两项。示例地址假定本机已有到中心的隧道，按实际连接替换。

```ini
CROSSAGENTS_HUB_URL=http://127.0.0.1:8321
CROSSAGENTS_NODE_TOKEN=<节点设备令牌>
```

执行 `systemctl --user enable --now crossagents-node`。日志可用 `journalctl --user -u crossagents-node -f` 查看。若需要注销后继续运行，请根据主机策略启用该用户的 linger。

## 有公网 IP 的中心

使用支持公网直连的 Linux CLI、Hub 和 Windows 桌面版（含连接助手）。升级前已配对的设备可以继续用原设备身份，不需要重新生成配对码。

1. 在云安全组和 Linux 防火墙中放行所选入站 **UDP** 端口。示例使用 4433，公网 IP 请替换成服务器的实际地址。Hub 的 HTTP 接口继续只监听本机。

   ```bash
   crossagents link on --public-addr 203.0.113.10:4433
   crossagents link status
   ```

   IPv6 写成 `--public-addr '[2001:db8::10]:4433'`。如果外部 UDP 4433 映射到本机 UDP 5500，追加 `--bind-port 5500`。使用自建 iroh 中继时，在同一条 `link on` 命令里追加 `--relay https://relay.example.com`。省略中继参数时使用公共中继。每次 `link on` 都会用本次参数替换入口设置，保存在 `<home>/link.json`，Hub 重启后自动恢复。

2. Windows 上打开「设置 → 连接 → 连接线路」，点「读取中心设置」，确认公网地址后点「验证并保存」。如果原来的配对码连接已离线，也能手动选「优先公网直连」并填写地址。原先通过 SSH 配对的设备需先连上原 SSH 隧道以读取公钥，之后也能选回「原 SSH 隧道」。

   仅首次配对时在 Linux 上运行 `crossagents link invite`，把一次性配对码粘贴到 Windows 的连接页。配对码含密钥，有效期 30 分钟，请只发给自己的设备。

3. 查看 Windows 的「现在连的是」。显示「公网直连」代表正在使用指定地址。每次建连先给这个地址 1.5 秒，失败则自动尝试打洞和中继。「直连」表示其他直连路径，「经中继」表示当前正在转发。若一直经中继，核对 UDP 放行、地址与端口映射，再点「重新连接」。Linux 上显示已监听仅说明本机绑定成功。

界面的毫秒数为 QUIC 当前路径的往返延迟，SSH 模式显示经隧道请求 Hub 健康检查的响应时间。会话加载还受聊天记录大小、服务端处理和界面渲染影响。

要恢复自动打洞，在中心运行 `crossagents link on`，然后在已有客户端重新读取并保存设置。要完全关闭入口，运行 `crossagents link off`。
