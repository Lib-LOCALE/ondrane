# Linux and Wayland

Ondrane selects native Wayland by default and uses the `ondrane` app ID. The optional XWayland preference is local to the application’s winit event-loop setup; it does not unset the session’s Wayland environment.

## Desktop integration

- File and folder selection prefers the XDG FileChooser portal; response subscription is established before opening the dialog. Cancellation stays an empty selection, not an error. Legacy zenity/kdialog fallbacks are used when the portal is unavailable.
- Idle inhibition prefers the XDG Inhibit portal, releasing its request on stop. A ScreenSaver D-Bus fallback is available. X11-only tools are not used as a Wayland capture substitute.

## Rendering and limitations

Video is decoded by the processor into a bounded RGBA frame pipeline; zero-copy GPU video and HDR passthrough are not supported. Slint can render the interface through OpenGL or its software backend.

Native Wayland drag-and-drop is limited by winit 0.30. Use the file picker, Ctrl+O or optional XWayland mode for that workflow. Absolute window positioning, always-on-top and wallpaper-style windows depend on compositor support. Do not infer full GNOME/KDE/COSMIC parity from one desktop’s test.
