# Pemia

<img src="assets/pemia-logo.png" alt="Pemia" width="128" height="128">

Pemia 是面向 macOS 的媒体优化应用。打开 **Pemia.app**，选择文件或文件夹，再选择处理方式。IMG 处理静态图像，VID 处理动画和视频。需要额外处理时，可选择高级 IMG 或高级 VID。

| 策略 | 用途 |
| --- | --- |
| Apple 归档 | 归档媒体，可选择导入 Apple 照片。图库核验和源文件清理各自有回执。 |
| 分发 | 用于本地或网站分发，视频目标为 AV1，符合条件的无损动画目标为 AVIF。 |
| 实时优化 | FluxDown 通过专用工作程序调用，协议见 [集成文档](../integrations/media-router/)。 |

首页和设置共用同一策略选择。设置中可以分别调整界面与文件的日志等级，初始值分别为警告和调试。处理记录区分已处理、保留、失败和待核验。已导入照片的数量与已清理源文件的数量分别统计。本地 IMG 任务通过交付核验后可以清理对应源文件。查看处理记录里的清理回执，可确认本次实际移除了哪些文件。

性能设置可优先降低内存占用，也可单独设置 FFmpeg 处理时限和 FFprobe 检测时限。留空即沿用当前环境或程序默认值。

macOS 版本依赖 Homebrew 的 x264、vvenc、vvdec、libheif 等媒体库。具体操作还会调用 cjxl、djxl、ffmpeg 和 ExifTool。

新安装将运行数据保存到 `~/.pemia`。已有安装可沿用原状态目录以继续未完成的任务。

[英文首页](../README.md) · [更新日志](CHANGELOG.md) · [文档索引](README.md)
