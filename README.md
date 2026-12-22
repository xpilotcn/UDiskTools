# UDiskTools

[![Release](https://img.shields.io/github/v/release/xpilotcn/UDiskTools?label=release&color=1FBF5B)](../../releases)
![Platform](https://img.shields.io/badge/platform-Windows%20x86__64-1FBF5B)
![Size](https://img.shields.io/badge/size-7.60%20MB-1FBF5B)
![Deps](https://img.shields.io/badge/runtime-none-1FBF5B)

**带上 U 盘，双击 `UDiskTools.exe` 和一份你收集多年的软件清单（可选），就能在任何一台新 PC 上还原你积攒多年的一整套 Windows 工具。**

UDiskTools 是一个 U 盘便携软件集合管理器：软件本体、清单、分类、笔记、更新记录，全部躺在这块 U 盘的目录里，**不写注册表、不写 AppData**。换一台电脑插上就能用，更换电脑再也不愁老软件被误删除。

![主界面](docs/screenshots/31-main.png)

## 它主要做什么

### 一、直接从 GitHub 装开源软件

粘贴一个项目地址（`https://github.com/owner/repo`），剩下的它自己做：取最新 release → 挑出 Windows x64 那个资产（优先安装版，没有就退便携 zip/7z）→ 下载解压 → 认出主程序 → 建成条目并归到分类里。

不用再去网页翻"到底哪个才是 Windows 版、哪个是源码包"。

### 二、一手实时更新

点「软件库更新」，多线程同时去查每个软件的上游最新版本，列出「本地版本 → 上游版本」的差异；有上游来源的才查，孤本自动跳过。

- 逐项更新或一次全部更新，都进同一个下载队列
- 下载走**镜像测速换源**（每 10 秒结一次速度账，慢了自动换下一个镜像），带**断点续传**，程序被关掉下次启动接着下
- 默认同时下 3 个（设置里 1~5 可调），失败可单独重试
- 更新前可选**保留旧版本**，后悔了能退回去

### 三、软件分类管理

一个软件包 = 一个目录 + 清单里一条记录，分类是自己定的：新增、重命名、排序、删除，目录名与分类解耦。

- 四种视图：大图标 / 图标+简介 / 详细列表 / 紧凑列表
- 收藏、最近使用、按名称/版本/体积/最近启动排序
- 搜索框边打边筛，**中文、标签、拼音首字母都认**（打 `wlgj` 能搜到「网络工具」）
- 详情抽屉里能看简介、上游 README、写自己的笔记

## 换电脑怎么用

1. 把 `UDiskTools.exe` 拷到新电脑（放 U 盘里也行）
2. 双击运行。空库时会问你：`拉取清单`（从本仓库取）或 `导入清单…`（拖入自己的 json 也行）
3. 内容区顶部会出现「N 个软件包还没有文件」，点**全部下载**把文件补回来

清单是纯文本 json，长这样：

```text
U盘\
├── UDiskTools.exe          ← 只有这个也够启动
├── apps\                    ← 软件本体（按分类分目录）
└── data\
    ├── catalog.json         ← 清单：有哪些软件、上游在哪、分类与笔记
    ├── settings.json        ← 设置
    └── logs\ resume\        ← 日志与断点续传记录
```

整个目录拷到别的盘、别的电脑都能直接用；只删 exe 不影响 `apps/` 与 `data/`。

## 说明

- Windows 10 / 11 x64，单文件，**不需要装任何运行库**（不装 .NET、不装 VC++）
- 只适合绿色版 / 便携软件；要装服务、写驱动的软件不适合放进来
- 只从软件作者公开发布的 release 取文件，不提供任何破解或修改版
- 版本记录见 [Releases](../../releases)，需求与实现细节见 `doc/01-需求规格说明书.md`
