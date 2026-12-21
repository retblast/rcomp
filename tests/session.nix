# Test the installed display-manager entry without opening a seat.
{
  pkgs ? import <nixpkgs> { },
}:

let
  fallback = pkgs.writeTextFile {
    name = "existing-session";
    destination = "/share/wayland-sessions/existing.desktop";
    passthru.providedSessions = [ "existing" ];
    text = ''
      [Desktop Entry]
      Name=Existing
      Type=Application
      Exec=/bin/false
    '';
  };
  evaluate =
    settings:
    (import <nixpkgs/nixos/lib/eval-config.nix> {
      inherit pkgs;
      modules = [
        ../nixos-module.nix
        {
          programs.rcomp = settings;
          services.displayManager = {
            sddm.enable = true;
            sessionPackages = [ fallback ];
            defaultSession = "existing";
          };
          system.stateVersion = "25.11";
        }
      ];
    }).config;
  shell = pkgs.writeShellScriptBin "rshell" "exit 0";
  terminal = pkgs.writeShellScriptBin "rterm" "exit 0";
  compositor = pkgs.writeShellScriptBin "rcomp" ''
    set -eu
    test "$XDG_CURRENT_DESKTOP" = rcomp
    test "$XDG_SESSION_TYPE" = wayland
    test -x "$RCOMP_SHELL"
    test "$RCOMP_RESTART_SHELL" = 1
    test "$RCOMP_DPMS_MS" = "$EXPECTED_DPMS"
    test "$RCOMP_TERMINAL" = ${terminal}/bin/rterm
    test "$(command -v rshell)" = ${shell}/bin/rshell
    test "$(command -v rterm)" = ${terminal}/bin/rterm
    for program in playerctl pamixer brightnessctl swaylock nautilus; do
      command -v "$program" >/dev/null
    done
    test "$#" = 3
    test "$1" = --drm
    test "$2" = "$EXPECTED_CARD"
    test "$3" = --rshell
    echo session-ok
  '';
  settings = {
    enable = true;
    package = compositor;
    shellPackage = shell;
    terminalPackage = terminal;
  };
  disabled = evaluate { };
  enabled = evaluate settings;
  custom = evaluate (settings // {
    drmDevice = "/dev/dri/by-path/test card";
    displayOffSeconds = 0;
    enablePolkitAgent = false;
  });
  session =
    config:
    "${config.services.displayManager.sessionData.desktops}/share/wayland-sessions/rcomp.desktop";
in
assert !(builtins.elem "rcomp" disabled.services.displayManager.sessionData.sessionNames);
assert builtins.elem "rcomp" enabled.services.displayManager.sessionData.sessionNames;
assert builtins.elem "existing" enabled.services.displayManager.sessionData.sessionNames;
assert enabled.services.displayManager.defaultSession == "existing";
assert !(disabled.systemd.user.services ? rcomp-polkit);
assert !(custom.systemd.user.services ? rcomp-polkit);
assert enabled.systemd.user.services.rcomp-polkit.partOf == [ "rcomp-session.target" ];
assert enabled.security.pam.services ? swaylock;
assert enabled.programs.rcomp.idleLockSeconds == 300;
assert enabled.systemd.user.services.rcomp-idle.partOf == [ "rcomp-session.target" ];
assert enabled.hardware.graphics.enable && enabled.security.polkit.enable;
assert enabled.xdg.portal.enable && enabled.xdg.portal.wlr.enable;
assert enabled.xdg.portal.wlr.settings.screencast.chooser_type == "simple";
assert pkgs.lib.hasPrefix "${pkgs.slurp}/bin/slurp "
  enabled.xdg.portal.wlr.settings.screencast.chooser_cmd;
pkgs.runCommand "rcomp-session-test"
  {
    nativeBuildInputs = [ pkgs.desktop-file-utils ];
  }
  ''
    set -eu
    check_session() {
      desktop-file-validate "$1"
      launcher=$(sed -n 's/^Exec=//p' "$1")
      test -x "$launcher"
      env -i PATH=/no-host-tools EXPECTED_CARD="$2" EXPECTED_DPMS="$3" "''${@:4}" "$launcher" | grep -x session-ok
    }
    check_session ${session enabled} auto 600000
    check_session ${session enabled} auto 750 RCOMP_DPMS_MS=750
    check_session ${session custom} '/dev/dri/by-path/test card' 0
    touch "$out"
  ''
