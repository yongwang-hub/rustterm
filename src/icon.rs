// RustTerm 应用图标：以代码描述的矢量图形（圆角方块 + 大写 "R"）。
//
// 这里不提交二进制图标资源，而是把 SVG 直接写成字符串常量：
//   * 构建脚本（build.rs）会用 resvg 把它光栅化成多尺寸 .ico，嵌入 exe 资源，
//     这样资源管理器、任务栏都能看到图标；
//   * 运行时把同一份 SVG 交给 Slint，作为窗口标题栏与任务栏图标。
// 因此整个项目只有这一处图标定义，改这里即可全项目生效。

pub const ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="rustterm-bg" x1="0" y1="0" x2="0.35" y2="1">
      <stop offset="0" stop-color="#1f5b70"/>
      <stop offset="1" stop-color="#0c2029"/>
    </linearGradient>
  </defs>
  <rect x="0" y="0" width="256" height="256" rx="56" ry="56" fill="url(#rustterm-bg)"/>
  <g fill="none" stroke="#7ee0be" stroke-width="40" stroke-linecap="butt" stroke-linejoin="round">
    <path d="M68 40 V216"/>
    <path d="M68 62 H130 A43 43 0 0 1 130 148 H68"/>
    <path d="M116 148 L200 212"/>
  </g>
</svg>"##;
