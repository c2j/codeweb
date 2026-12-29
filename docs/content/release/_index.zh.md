---
title: 发布
linkTitle: 发布
description: codeweb 的版本与发布方式。
weight: 200
---

## 版本发布 {#releases}

codeweb 的版本号维护在 `Cargo.toml` 中，并在 GitHub 上打 tag。当前应用版本为 **0.9.11**。发布说明与 tag 归档发布在 GitHub [releases 页面](https://github.com/c2j/codeweb/releases)。

## 安装方式 {#installing}

codeweb 以源码形式分发。按需要的 feature 组合自行构建二进制——见[快速上手]({{< relref "/docs/getting-started.md" >}}#build-from-source):

```bash
git clone https://github.com/c2j/codeweb.git
cd codeweb
cargo build --release --features full   # 也可选择更小的 feature 组合
```

`cargo build` 读取 `Cargo.lock`，新克隆的仓库能复现发布时所测试的精确依赖版本。

## 多平台构建 {#multi-platform-builds}

独立的 GitHub Actions workflow 会在每个发布 tag 上为受支持平台构建产物。产物与发布说明一同出现在 release 页面。
