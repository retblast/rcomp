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
    swaylock
    nautilus
    xwayland
  ];
  programs = [
    cfg.package
    cfg.shellPackage
    cfg.terminalPackage
  ]
  ++ helpers;
  lock = "${pkgs.swaylock}/bin/swaylock -f";
  sessionShell = pkgs.writeShellScript "rcomp-start-shell" ''
    if [ -z "''${DISPLAY:-}" ]; then
      ${pkgs.systemd}/bin/systemctl --user unset-environment DISPLAY || true
      ${pkgs.dbus}/bin/dbus-update-activation-environment --systemd DISPLAY= || true
    fi
    if ${pkgs.dbus}/bin/dbus-update-activation-environment --systemd \
      WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE NIXOS_OZONE_WL ''${DISPLAY:+DISPLAY}; then
      ${pkgs.systemd}/bin/systemctl --user start rcomp-session.target
      # The portal frontend can outlive the previous compositor on fast relogin.
      ${lib.optionalString config.xdg.portal.wlr.enable ''
        ${pkgs.systemd}/bin/systemctl --user --no-block start xdg-desktop-portal-wlr.service
      ''}
    fi
    exec "${cfg.shellPackage}/bin/rshell"
  '';
  launcher = pkgs.writeShellScriptBin "rcomp-session" ''
    hm_vars="/etc/profiles/per-user/''${USER:-$(${pkgs.coreutils}/bin/id -un)}/etc/profile.d/hm-session-vars.sh"
    if [[ -r "$hm_vars" ]]; then
      . "$hm_vars"
    fi
    export PATH="${lib.makeBinPath programs}:$PATH"
    export RCOMP_SHELL="${sessionShell}"
    export RCOMP_RESTART_SHELL=1
    export RCOMP_DPMS_MS="''${RCOMP_DPMS_MS:-${toString (cfg.displayOffSeconds * 1000)}}"
    export RCOMP_TERMINAL="${cfg.terminalPackage}/bin/rterm"
    export XDG_CURRENT_DESKTOP=rcomp
    export XDG_SESSION_TYPE=wayland
    export NIXOS_OZONE_WL="''${NIXOS_OZONE_WL:-1}"
    status=0
    "${cfg.package}/bin/rcomp" --drm ${lib.escapeShellArg cfg.drmDevice} --rshell || status=$?
    if [[ -n "''${XDG_RUNTIME_DIR:-}" ]]; then
      ${pkgs.systemd}/bin/systemctl --user stop rcomp-session.target
    fi
    exit "$status"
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
    enablePolkitAgent = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Start a fallback graphical polkit agent with RComp. Disabled by default because RShell provides the session agent; enable this if the session shell does not register one.";
    };
    idleLockSeconds = lib.mkOption {
      type = lib.types.ints.positive;
      default = 300;
      description = "Seconds of inactivity before the RComp session locks.";
    };
    displayOffSeconds = lib.mkOption {
      type = lib.types.ints.between 0 4294967; # The compositor takes u32 milliseconds.
      default = 600;
      description = "Seconds of inactivity before locked displays power off. Zero disables display power-off. RCOMP_DPMS_MS overrides this value.";
    };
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
    security.pam.services.swaylock = { };
    systemd.user.services.rcomp-polkit = lib.mkIf cfg.enablePolkitAgent {
      description = "RComp session authentication agent";
      wantedBy = [ "rcomp-session.target" ];
      partOf = [ "rcomp-session.target" ];
      serviceConfig = {
        ExecStart = "${pkgs.kdePackages.polkit-kde-agent-1}/libexec/polkit-kde-authentication-agent-1";
        Restart = "on-failure";
        RestartSec = 2;
        TimeoutStopSec = 5;
      };
    };
    systemd.user.services.rcomp-idle = {
      description = "Lock the RComp session on idle or before sleep";
      wantedBy = [ "rcomp-session.target" ];
      partOf = [ "rcomp-session.target" ];
      serviceConfig = {
        ExecStart = lib.escapeShellArgs [
          "${pkgs.swayidle}/bin/swayidle"
          "-w"
          "timeout"
          (toString cfg.idleLockSeconds)
          lock
          "before-sleep"
          lock
          "lock"
          lock
        ];
        Restart = "on-failure";
        RestartSec = 2;
      };
    };
    systemd.user.targets.rcomp-session = {
      description = "RComp graphical session";
      bindsTo = [ "graphical-session.target" ];
      before = [ "graphical-session.target" ];
    };
    xdg.portal = {
      enable = lib.mkDefault true;
      wlr.enable = lib.mkDefault true;
      # The backend's automatic chooser can fall back to an arbitrary output.
      wlr.settings.screencast = {
        chooser_type = lib.mkDefault "simple";
        chooser_cmd = lib.mkDefault "${pkgs.slurp}/bin/slurp -f 'Monitor: %o' -or";
      };
      extraPortals = [ pkgs.xdg-desktop-portal-gtk ];
      config.rcomp.default = lib.mkDefault [ "gtk" ];
      config.rcomp."org.freedesktop.impl.portal.ScreenCast" = lib.mkDefault [ "wlr" ];
      config.rcomp."org.freedesktop.impl.portal.Screenshot" = lib.mkDefault [ "wlr" ];
    };
  };
}
