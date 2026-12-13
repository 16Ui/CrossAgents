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
