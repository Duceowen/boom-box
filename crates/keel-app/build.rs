// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#[cfg(windows)]
fn main() {
    let mut res = winres::WindowsResource::new();
    res.set_icon("../../assets/boombox.ico");
    res.compile().unwrap();
}

#[cfg(not(windows))]
fn main() {}