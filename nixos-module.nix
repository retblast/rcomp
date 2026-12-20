{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.rcomp;
  helpers = with pkgs; [
    playerctl
    pamixer
    brightnessctl
  ];
  programs = [
    cfg.package
    cfg.shellPackage
    cfg.terminalPackage
  ]
  ++ helpers;
  launcher = pkgs.writeShellScriptBin "rcomp-session" ''
    export PATH="${lib.makeBinPath programs}:$PATH"
    export RCOMP_TERMINAL="${cfg.terminalPackage}/bin/rterm"
    export XDG_CURRENT_DESKTOP=rcomp
    export XDG_SESSION_TYPE=wayland
    exec "${cfg.package}/bin/rcomp" --drm ${lib.escapeShellArg cfg.drmDevice} --rshell
  '';
  desktop = pkgs.writeTextFile {
    name = "rcomp-wayland-session";
    destination = "/share/wayland-sessions/rcomp.desktop";
    passthru.providedSessions = [ "rcomp" ];
    text = ''
      [Desktop Entry]
      Name=RComp
      Comment=Wayland desktop with RShell
      Exec=${launcher}/bin/rcomp-session
      Type=Application
    '';
  };
in
{
  options.programs.rcomp = {
    enable = lib.mkEnableOption "the RComp Wayland session";
    package = lib.mkOption {
      type = lib.types.package;
      default = import ./default.nix { inherit pkgs; };
      defaultText = "the RComp package from this checkout";
      description = "Compositor package to use for the session.";
    };
    shellPackage = lib.mkPackageOption pkgs "rshell" { };
    terminalPackage = lib.mkPackageOption pkgs "rterm" { };
    drmDevice = lib.mkOption {
      type = lib.types.either (lib.types.enum [ "auto" ]) (lib.types.strMatching "/dev/dri/.+");
      default = "auto";
      description = "DRM card path or automatic selection on the active seat.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = programs ++ [ launcher ];
    services.displayManager.sessionPackages = [ desktop ];
    services.graphical-desktop.enable = true;
    hardware.graphics.enable = true;
    security.polkit.enable = true;
    xdg.portal = {
      enable = lib.mkDefault true;
      wlr.enable = lib.mkDefault true;
      extraPortals = [ pkgs.xdg-desktop-portal-gtk ];
      config.rcomp.default = lib.mkDefault [ "gtk" ];
      config.rcomp."org.freedesktop.impl.portal.ScreenCast" = lib.mkDefault [ "wlr" ];
      config.rcomp."org.freedesktop.impl.portal.Screenshot" = lib.mkDefault [ "wlr" ];
    };
  };
}
