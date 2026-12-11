Based on gpui-pre-apple 0.3.12 (Zed d2a4fb6, Apache-2.0). Changes for Midulive:

- build.rs reads the existing sibling gpui-pre instead of a second copy of its sources.
- metal_renderer.rs and shaders.metal accept NV12 video-range BT.709 in addition to the upstream full-range BT.601 format. Only pass 709 program buffers to the video-range path.
