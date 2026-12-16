# 第三方来源与许可

HID++ 运行态 DPI 与回报率解析参考 libratbag 固定提交
`f77322f9c8fa3d6ef27685628a5bed8080954ac9`。上游资料用于协议实现，
不代表 PeriphHub 已完成对应设备的真机验证。

- [src/hidpp20.c](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c)：`0x2201`、`0x8060` 和电量读取。
- [src/driver-hidpp20.c](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/driver-hidpp20.c)：DPI 合法值与回报率支持列表。
- [GPW 型号定义](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/data/devices/logitech-g-pro-wireless.device)：型号标识与设备索引。
- [COPYING](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/COPYING)：下方完整 MIT 文本。

相关源码还带有以下署名，适用同一 MIT 许可：

```text
src/hidpp20.c:
Copyright 2015 Benjamin Tissoires <benjamin.tissoires@gmail.com>
Copyright 2015 Red Hat, Inc

src/driver-hidpp20.c:
Copyright 2013-2015 Benjamin Tissoires <benjamin.tissoires@gmail.com>
Copyright 2013-2015 Red Hat, Inc
```

上游 `COPYING` 原文：

```text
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
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```
