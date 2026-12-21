OPTIONS := "-fPIC -std=c++23 -fuse-ld=mold"
DBG_OPTS := f'{{OPTIONS}} -g -fsanitize=address -pthread'
DEPS := "Qt6Core Qt6Widgets Qt6Multimedia Qt6MultimediaWidgets nlohmann_json"
CFLAGS := shell(f'pkg-config --cflags {{DEPS}}')
LIBS := shell(f'pkg-config --libs {{DEPS}}')
EXE := "rkwb"
LOCAL_PATH := f'/usr/local/bin/{{EXE}}'
RUST_LIB := "-Lworker/target/release -lrkwb"

QTTOOLS := `pkg-config --variable=libexecdir Qt6Core`
MOC := f'{{QTTOOLS}}/moc'
UIC := f'{{QTTOOLS}}/uic'

build:
    {{MOC}} mainwindow.h > moc_mainwindow.cpp
    {{UIC}} mainwindow.ui > ui_mainwindow.h
    {{MOC}} settingsdialog.h > moc_settingsdialog.cpp
    {{UIC}} settingsdialog.ui > ui_settingsdialog.h
    cargo build --release --manifest-path=worker/Cargo.toml
    g++ *.cpp {{LIBS}} {{CFLAGS}} {{RUST_LIB}} {{OPTIONS}} -o {{EXE}}

install:
    @if [ ! -f {{EXE}} ]; then \
        just build; \
    fi; \
    cp {{EXE}} {{LOCAL_PATH}}

TOOLS_DIR := ".appimage-tools"
APPDIR := "build/AppDir"

# Build an AppImage (downloads linuxdeploy + Qt plugin on first use)
appimage: build
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p {{TOOLS_DIR}}
    base=https://github.com/linuxdeploy
    [ -x {{TOOLS_DIR}}/linuxdeploy ] || { curl -L -o {{TOOLS_DIR}}/linuxdeploy $base/linuxdeploy/releases/download/continuous/linuxdeploy-x86_64.AppImage; chmod +x {{TOOLS_DIR}}/linuxdeploy; }
    [ -x {{TOOLS_DIR}}/linuxdeploy-plugin-qt ] || { curl -L -o {{TOOLS_DIR}}/linuxdeploy-plugin-qt $base/linuxdeploy-plugin-qt/releases/download/continuous/linuxdeploy-plugin-qt-x86_64.AppImage; chmod +x {{TOOLS_DIR}}/linuxdeploy-plugin-qt; }
    rm -rf {{APPDIR}}
    export PATH="$PWD/{{TOOLS_DIR}}:$PATH"
    export APPIMAGE_EXTRACT_AND_RUN=1
    export QMAKE="$(command -v qmake6 || command -v qmake)"
    export EXTRA_QT_PLUGINS="multimedia;platforms;wayland-shell-integration;wayland-graphics-integration-client"
    export LDAI_OUTPUT="{{EXE}}-x86_64.AppImage"
    linuxdeploy --appdir {{APPDIR}} \
        --executable {{EXE}} \
        --desktop-file packaging/rkwb.desktop \
        --icon-file packaging/rkwb.svg \
        --plugin qt --output appimage
