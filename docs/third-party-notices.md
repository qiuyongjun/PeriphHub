# 第三方来源与许可

GPW HID++ 运行态适配参考 libratbag 的 `src/hidpp20.c`，固定提交为
[`f77322f9c8fa3d6ef27685628a5bed8080954ac9`](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c)。
上游资料用于协议实现，不代表 PeriphHub 已完成对应设备的真机验证。参考文件：

- [src/hidpp20.c](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c)：`0x2201`、`0x8060` 和电量读取。
- [src/driver-hidpp20.c](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/driver-hidpp20.c)：DPI 合法值与回报率支持列表。
- [GPW 型号定义](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/data/devices/logitech-g-pro-wireless.device)：型号标识与设备索引。
- [COPYING](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/COPYING)：MIT 全文与上游署名。

来源文件采用 MIT 许可，保留以下通知。

GPW 接收器身份与 USB 标识另参考 Solaar 固定提交
[`e7304c4c451cc9bb4f206a914844525e67856a28`](https://github.com/pwr-Solaar/Solaar/tree/e7304c4c451cc9bb4f206a914844525e67856a28)。
Solaar 使用 GPL；本项目仅核对协议事实，接收器 Rust 实现独立编写，不复制其
源码。具体文件和适配边界见 [gpw-adaptation.md](gpw-adaptation.md)。

Copyright 2015 Benjamin Tissoires <benjamin.tissoires@gmail.com>

Copyright 2015 Red Hat, Inc
Copyright 2013-2015 Benjamin Tissoires <benjamin.tissoires@gmail.com>
Copyright © 2015-2017 Red Hat, Inc.
Copyright © 2015 David Herrmann <dh.herrmann@gmail.com>

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the "Software"),
to deal in the Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, sublicense,
and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice (including the next
paragraph) shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
