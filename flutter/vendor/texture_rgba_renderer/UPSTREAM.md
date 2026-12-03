# Vendored texture RGBA renderer

The Dart package and Linux, macOS and Windows plugin sources come from
[rustdesk-org/flutter_texture_rgba_renderer](https://github.com/rustdesk-org/flutter_texture_rgba_renderer)
at commit `42797e0f03141dc2b585f76c64a13974508058b4`. See [LICENSE](LICENSE)
for the Apache License 2.0. The upstream example application is available at
that commit.

RustDesk adds the macOS `rd_rgba_desktop_get_v1` C ABI and the
`createTextureV1` and `closeTextureV1` method calls. See
[the native header](macos/Classes/rd_rgba_desktop_v1.h) for image ownership and
status codes. The fork retains the original Dart API and plugin entry points.
Swift's generated Objective-C header imports
[the module's public header](macos/Classes/texture_rgba_renderer.h) for the
desktop C declarations.

Selected texture teardown follows RustDesk's window-close and plugin-disposal
paths. Independently shutting down a retained Flutter engine while its window
stays open is unsupported; that lifecycle can retain a pending selected frame
until the view is closed.
