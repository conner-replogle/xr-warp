-- The simulation's Hyprland (scripts/sim): nested in another compositor's window. Its own output
-- (WAYLAND-1) stands in for the glasses (xr-warp --preview draws there); SIM-A and SIM-B, headless,
-- stand in for two monitors side by side, as on the desk (made by sim.py up).
hl.monitor({ output = "WAYLAND-1", mode = "1280x800", position = "0x20000", scale = 1 })
hl.monitor({ output = "SIM-A", mode = "2560x1440@60", position = "0x0", scale = 1.5 })
hl.monitor({ output = "SIM-B", mode = "2560x1440@60", position = "1707x0", scale = 1 })
hl.config({
  general = { gaps_in = 2, gaps_out = 4, border_size = 1 },
  decoration = { rounding = 0 },
  animations = { enabled = true },
  misc = { disable_hyprland_logo = true, disable_splash_rendering = true },
  input = { follow_mouse = 1 },
})
hl.bind("SUPER + mouse:272", hl.dsp.window.drag(), { mouse = true })
hl.bind("SUPER + mouse:273", hl.dsp.window.resize(), { mouse = true })
