> 这是 [wqkx/ishell](https://github.com/wqkx/ishell) 的非官方修改版。新增内容见[仓库首页](https://github.com/wangjingzheng/vps)；有问题请在本仓库反馈，不要打扰原作者。

## 下载哪个文件

| 你的电脑 | 下载这个 |
|---|---|
| Mac（Apple 芯片：M1、M2、M3、M4…） | `ishell-macos-aarch64.app.zip` |
| Mac（Intel 芯片） | `ishell-macos-x86_64.app.zip` |
| Windows | `ishell-windows-x86_64.zip` |
| Linux | `ishell-linux-x86_64.tar.gz`（ARM 机器用 `ishell-linux-aarch64.tar.gz`） |

不知道 Mac 是哪种芯片：点屏幕左上角的苹果图标 →「关于本机」，「芯片」写着 Apple M… 的选第一个，「处理器」写着 Intel 的选第二个。

## Mac 安装

1. 双击下载的 zip，解压出 iShell。
2. 把 iShell 拖进「应用程序」文件夹；已经装过旧版的，选「替换」。
3. **第一次打开会被系统拦下**：这个版本没有苹果的付费开发者签名，不是文件有问题。
   1. 先双击打开一次，看到提示后点「完成」。
   2. 打开「系统设置 → 隐私与安全性」，在页面下方找到 iShell，点「仍要打开」，然后输入开机密码。

   以后就能正常打开了。熟悉「终端」的话，也可以运行一次：`xattr -dr com.apple.quarantine /Applications/iShell.app`
4. 打开时如果弹出「iShell 想要使用钥匙串中的机密信息」，输入开机密码后点「始终允许」。这是 iShell 在读取你保存的密码，更新版本后可能会再问一次。

## Windows 安装

1. 解压 zip，得到 `ishell.exe`，放到一个固定的文件夹里，比如「文档\iShell」。右键它 →「发送到」→「桌面快捷方式」，以后从桌面打开。
2. 第一次运行时，如果出现「Windows 已保护你的电脑」，点「更多信息」→「仍要运行」。

## 更新

下载新版本，按上面的步骤覆盖安装即可，连接和设置都会保留。想在发新版时收到通知，就在[仓库页面](https://github.com/wangjingzheng/vps)右上角点 Watch → Custom → 勾选 Releases。

---

**English:** pick the file for your computer from the table above. On macOS, the first launch is blocked because the app is not notarized: open it once, then go to System Settings → Privacy & Security → Open Anyway. On Windows, click "More info" → "Run anyway" if SmartScreen appears.
