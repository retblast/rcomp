# Supply the same two R-suite packages as the desktop configuration.
{
  pkgs ? import <nixpkgs> { },
  shellPackage ? pkgs.rshell,
  terminalPackage ? pkgs.rterm,
  sddm ? false,
  screencast ? false,
}:
let
  python = pkgs.python3.withPackages (ps: [
    ps.dbus-python
    ps.pygobject3
    ps.pycairo
  ]);
  reader =
    pkgs.runCommand "read-stream"
      {
        nativeBuildInputs = [
          pkgs.stdenv.cc
          pkgs.pkg-config
        ];
        buildInputs = [ pkgs.pipewire pkgs.gst_all_1.gst-plugins-base ];
      }
      ''
        mkdir -p $out
        cc -Wall -Wextra -Werror ${./stream.c} -o $out/read-stream $(pkg-config --cflags --libs libpipewire-0.3)
        cc -Wall -Wextra -Werror ${./gst-stream.c} -o $out/gst-stream $(pkg-config --cflags --libs gstreamer-app-1.0 gstreamer-video-1.0)
      '';
  probe = pkgs.writeShellScript "portal-probe" ''
    export PATH=${reader}:$PATH
    export GST_PLUGIN_SYSTEM_PATH_1_0=${
      pkgs.lib.makeSearchPath "lib/gstreamer-1.0" [
        pkgs.pipewire
        pkgs.gst_all_1.gstreamer.out
        pkgs.gst_all_1.gst-plugins-base
      ]
    }
    export GI_TYPELIB_PATH=${
      pkgs.lib.makeSearchPath "lib/girepository-1.0" [
        pkgs.gtk3
        pkgs.gobject-introspection
        pkgs.gdk-pixbuf
        pkgs.pango.out
        pkgs.atk
        pkgs.harfbuzz
      ]
    }
    exec ${python}/bin/python ${./screencast.py} "$@"
  '';
in
pkgs.testers.runNixOSTest {
  name = if sddm then "rcomp-sddm" else "rcomp-login";
  enableOCR = sddm;
  nodes.machine =
    { config, lib, ... }:
    let
      desktop = lib.findFirst (
        pkg: builtins.elem "rcomp" pkg.providedSessions
      ) (throw "RComp session missing") config.services.displayManager.sessionPackages;
    in
    {
      imports = [ ../nixos-module.nix ];
      programs.rcomp = {
        enable = true;
        inherit shellPackage terminalPackage;
        idleLockSeconds = 30;
        displayOffSeconds = 35;
      };
      security.polkit.adminIdentities = [ "unix-user:alice" ];
      environment.sessionVariables.VK_DRIVER_FILES =
        "${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.x86_64.json";
      users.users.alice = {
        isNormalUser = true;
        uid = 1000;
        password = "guest";
      };
      services.getty.autologinUser = lib.mkIf (!sddm) "alice";
      services.displayManager = lib.mkIf sddm {
        sddm.enable = true;
        defaultSession = "rcomp";
      };
      services.xserver.enable = sddm;
      virtualisation = {
        memorySize = 3072;
        cores = 4;
        qemu.options = [ "-vga none -device virtio-gpu-pci" ];
      };
      programs.bash.loginShellInit = lib.mkIf (!sddm) ''
        if [ "$(tty)" = /dev/tty1 ] && [ "$USER" = alice ]; then
          entry=${desktop}/share/wayland-sessions/rcomp.desktop
          launcher=$(sed -n 's/^Exec=//p' "$entry")
          exec "$launcher" >"$HOME/session.log" 2>&1
        fi
      '';
    };
  testScript = ''
    import json
    from typing import Any
    from datetime import timedelta

    machine.start()
    machine.wait_for_unit("multi-user.target")
    user = "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=rcomp-0 "
    deadline = timedelta(seconds=45)
    session_log = "/home/alice/${
      if sddm then ".local/share/sddm/wayland-session.log" else "session.log"
    }"

    def login() -> None:
        if ${if sddm then "True" else "False"}:
            machine.wait_for_text("(?i)select your user", timeout=deadline)
            machine.send_chars("guest\n")
            machine.wait_until_succeeds("loginctl show-session $(loginctl show-user alice -p Display --value) -p Type --value | grep -x wayland", timeout=deadline)

    appearance = "org.meniscus.Appearance1"
    snapshot = user + f"busctl --user --json=short call {appearance} /org/meniscus/Appearance1 {appearance} GetSnapshot"

    def check_appearance() -> dict[str, Any]:
        machine.wait_until_succeeds(snapshot, timeout=deadline)
        owner = machine.succeed(user + "busctl --user --json=short call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus GetConnectionUnixProcessID s " + appearance)
        compositor, = machine.succeed("pgrep -u alice -x rcomp").split()
        assert json.loads(owner)["data"] == [int(compositor)]
        payload, = json.loads(machine.succeed(snapshot))["data"]
        settings = json.loads(payload)
        assert settings["version"] == 1
        return settings

    def check_portals() -> None:
        machine.wait_until_succeeds(user + "systemctl --user is-active graphical-session.target", timeout=deadline)
        for item in ["WAYLAND_DISPLAY=rcomp-0", "XDG_CURRENT_DESKTOP=rcomp", "XDG_SESSION_TYPE=wayland"]:
            machine.succeed(user + f"systemctl --user show-environment | grep -Fx {item}")
        machine.wait_until_succeeds(user + "busctl --user get-property org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop org.freedesktop.portal.Screenshot version", timeout=deadline)
        machine.wait_until_succeeds(user + "systemctl --user is-active xdg-desktop-portal-wlr.service", timeout=deadline)
        machine.succeed(user + "busctl --user get-property org.freedesktop.impl.portal.desktop.wlr /org/freedesktop/portal/desktop org.freedesktop.impl.portal.ScreenCast version")

    ${pkgs.lib.optionalString screencast ''
      def check_stream(output: dict, color: str) -> None:
          for action in ["cancel", "accept", "gstreamer"]:
              log = f"/tmp/portal-{color}-{action}"
              machine.succeed(f"({user}timeout 30 ${probe} {output['width']} {output['height']} {color} {action} && echo DONE) >{log} 2>&1 &")
              machine.wait_until_succeeds("pgrep -u alice -x slurp", timeout=timedelta(seconds=8))
              machine.sleep(duration=timedelta(milliseconds=500))
              if action == "cancel":
                  machine.send_key("esc")
                  expected = "SCREENCAST_CANCELLED"
              else:
                  machine.send_monitor_command("mouse_move 120 100")
                  machine.sleep(duration=timedelta(milliseconds=200))
                  machine.send_monitor_command("mouse_button 1")
                  machine.sleep(duration=timedelta(milliseconds=100))
                  machine.send_monitor_command("mouse_button 0")
                  expected = "SCREENCAST_OK"
              machine.wait_until_succeeds(f"grep -q ^{expected} {log} && grep -qx DONE {log}", timeout=timedelta(seconds=18))
              print(machine.succeed(f"cat {log}"))
              machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"windows\":[]'", timeout=deadline)
    ''}

    def check_agent(approve: bool) -> None:
        machine.succeed(user + "systemctl --user is-active rcomp-polkit.service")
        pid = int(machine.succeed("pgrep -u alice -x rcomp"))
        start = int(machine.succeed(f"awk '{{print $22}}' /proc/{pid}/stat"))
        machine.succeed("rm -f /run/auth-result")
        command = f"${pkgs.polkit}/bin/pkcheck --process {pid},{start},1000 --allow-user-interaction --action-id org.freedesktop.policykit.exec"
        machine.succeed(f"({command} && echo 0 || echo $?) >/run/auth-result 2>/run/auth-log </dev/null &")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -i polkit", timeout=deadline)
        machine.wait_until_succeeds(
            user + "rcomp --snapshot | grep -i polkit | grep -F '\"focused\":true'",
            timeout=deadline,
        )
        prompt, = json.loads(machine.succeed(user + "rcomp --snapshot"))["windows"]
        assert prompt["focused"] and prompt["visible"]
        if approve:
            machine.send_chars("guest\n")
        else:
            machine.send_key("esc")
        machine.wait_until_succeeds("test -s /run/auth-result", timeout=deadline)
        result = int(machine.succeed("cat /run/auth-result").splitlines()[-1])
        assert result == (0 if approve else 1), machine.execute("cat /run/auth-log")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"windows\":[]'", timeout=deadline)

    def check_files() -> None:
        machine.send_key("meta_l-e")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -i nautilus", timeout=deadline)
        files, = json.loads(machine.succeed(user + "rcomp --snapshot"))["windows"]
        assert files["app_id"] == "org.gnome.Nautilus" and files["focused"] and files["visible"]
        machine.send_key("meta_l-q")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"windows\":[]'", timeout=deadline)

    def unlock(generation: str, workspace: int, wait: timedelta, check_power: bool = False) -> None:
        probe = user + f"rcomp --focus-workspace {generation} {workspace} 87"
        machine.wait_until_succeeds("pgrep -u alice -x 'swaylock|[.]swaylock-wrapp'", timeout=wait)
        rejected = f'if reply=$({probe}); then exit 1; fi; grep -w unavailable <<< "$reply"'
        machine.wait_until_succeeds(rejected, timeout=deadline)
        if check_power:
            machine.wait_until_succeeds("grep -qx Off /sys/class/drm/card*-*/dpms", timeout=deadline)
            machine.send_key("left")
            machine.wait_until_succeeds("grep -qx On /sys/class/drm/card*-*/dpms", timeout=deadline)
            machine.succeed(rejected)
        machine.send_chars("guest\n")
        machine.wait_until_succeeds(probe + " | grep -w applied", timeout=deadline)
        machine.wait_until_succeeds("! pgrep -u alice -x 'swaylock|[.]swaylock-wrapp'", timeout=deadline)

    try:
        login()
        machine.wait_until_succeeds(user + "rshell ping | grep -x pong", timeout=deadline)
        check_portals()
        initial = check_appearance()
        assert initial["highContrast"] is False
        machine.succeed(user + "mkdir -p /home/alice/.config/meniscus")
        machine.succeed("""echo '{"highContrast":true}' | """ + user + "tee /home/alice/.config/meniscus/overlay.json")
        machine.wait_until_succeeds(snapshot + " | grep -q 'highContrast[^,]*true'", timeout=deadline)
        updated = check_appearance()
        assert updated["highContrast"] is True and updated["generation"] > initial["generation"]
        machine.succeed("test $(pgrep -u alice -x 'rshell|[.]rshell-wrapped' | wc -l) = 1")
        machine.succeed(f"grep -E 'KMS selected /dev/dri/card[0-9]+ on seat0' {session_log}")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"work_area\":{\"x\":0,\"y\":36,'", timeout=deadline)
        state = json.loads(machine.succeed(user + "rcomp --snapshot"))
        assert len(state["outputs"]) == 1
        assert not state["windows"]
        ${pkgs.lib.optionalString screencast "check_stream(state[\"outputs\"][0], '2468ac')"}
        check_files()
        check_agent(False)
        machine.send_key("meta_l-ret")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -i rterm", timeout=deadline)
        terminal, = json.loads(machine.succeed(user + "rcomp --snapshot"))["windows"]
        assert terminal["app_id"] == "rterm" and terminal["focused"] and terminal["visible"]
        machine.succeed(user + "systemctl --user is-active rcomp-idle.service")
        machine.send_key("meta_l-l")
        unlock(state["generation"], state["outputs"][0]["workspace"], timedelta(seconds=8))
        assert json.loads(machine.succeed(user + "rcomp --snapshot"))["windows"] == [terminal]
        # Target the foreground seat session. The test driver's shell has no seat.
        seat_session = machine.succeed("loginctl show-seat seat0 -p ActiveSession --value").strip()
        assert seat_session
        machine.succeed(f"loginctl show-session {seat_session} -p Name --value | grep -x alice")
        machine.succeed(f"loginctl lock-session {seat_session}")
        unlock(state["generation"], state["outputs"][0]["workspace"], timedelta(seconds=8))
        assert json.loads(machine.succeed(user + "rcomp --snapshot"))["windows"] == [terminal]
        machine.send_key("meta_l-q")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"windows\":[]'", timeout=deadline)
        # Launch the installed desktop entry through RShell's search worker.
        machine.succeed(user + "rshell launcher | grep -x opened")
        # The shell acknowledges the request before its keyboard surface maps.
        machine.sleep(duration=timedelta(milliseconds=500))
        machine.send_chars("rterm")
        machine.sleep(duration=timedelta(milliseconds=500))
        machine.send_key("ret")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -i rterm", timeout=deadline)
        launched, = json.loads(machine.succeed(user + "rcomp --snapshot"))["windows"]
        assert launched["app_id"] == "rterm" and launched["focused"] and launched["visible"]
        assert launched["id"] != terminal["id"]

        # Crash only the guest shell. Its launched terminal must outlive it.
        shell_pid = "pgrep -u alice -x 'rshell|[.]rshell-wrapped'"
        terminal_pid = "pgrep -u alice -x 'rterm|[.]rterm-wrapped'"
        old_shell, = machine.succeed(shell_pid).split()
        client, = machine.succeed(terminal_pid).split()
        machine.succeed(f"kill -KILL {int(old_shell)}")
        machine.wait_until_succeeds(f"test ! -d /proc/{int(old_shell)}", timeout=deadline)
        machine.wait_until_succeeds(user + "rshell ping | grep -x pong", timeout=deadline)
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"work_area\":{\"x\":0,\"y\":36,'", timeout=deadline)
        new_shell, = machine.succeed(shell_pid).split()
        assert new_shell != old_shell
        assert check_appearance() == updated
        assert machine.succeed(terminal_pid).split() == [client]
        recovered = json.loads(machine.succeed(user + "rcomp --snapshot"))
        assert recovered["generation"] == state["generation"]
        assert recovered["windows"] == [launched]

        # Navigate from the compositor, then return through the first bar button.
        machine.send_key("ctrl-alt-right")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"number\":2'", timeout=deadline)
        away = json.loads(machine.succeed(user + "rcomp --snapshot"))
        assert away["outputs"][0]["workspace"] != state["outputs"][0]["workspace"]
        assert not away["windows"][0]["visible"]
        machine.sleep(duration=timedelta(milliseconds=500))
        tablet, = [line for line in machine.send_monitor_command("info mice").splitlines() if "QEMU HID Tablet" in line]
        mouse_id = tablet.split("#")[1].split(":")[0]
        machine.send_monitor_command(f"mouse_set {mouse_id}")
        # The QEMU tablet uses a 15-bit coordinate range.
        output = state["outputs"][0]
        assert machine.qmp_client is not None
        motion: dict[str, Any] = {"events": [
            {"type": "abs", "data": {"axis": axis, "value": position * 32767 // length}}
            for axis, position, length in [("x", 24, output["width"]), ("y", 16, output["height"])]
        ]}
        machine.qmp_client.send("input-send-event", motion)
        machine.sleep(duration=timedelta(milliseconds=200))
        machine.send_monitor_command("mouse_button 1")
        machine.sleep(duration=timedelta(milliseconds=100))
        machine.send_monitor_command("mouse_button 0")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"visible\":true'", timeout=timedelta(seconds=8))
        returned = json.loads(machine.succeed(user + "rcomp --snapshot"))
        assert returned["outputs"][0]["workspace"] == state["outputs"][0]["workspace"]
        assert returned["windows"] == [launched]
        # Leave the launched client open to check teardown on logout.
        previous = machine.succeed("pgrep -u alice -x 'rcomp|rshell|[.]rshell-wrapped|rterm|[.]rterm-wrapped'").split()
        assert len(previous) == 3
        idle_pid = machine.succeed(user + "systemctl --user show rcomp-idle.service -p MainPID --value").strip()
        assert int(idle_pid) > 0
        previous.append(idle_pid)
        agent_pid = int(machine.succeed(user + "systemctl --user show rcomp-polkit.service -p MainPID --value"))
        assert agent_pid > 0
        previous.append(str(agent_pid))
        generation = state["generation"]
        reply = machine.succeed(user + f"rcomp --logout {generation} confirm 80")
        assert json.loads(reply)["result"] == "applied"
        for pid in previous:
            machine.wait_until_succeeds(f"test ! -d /proc/{pid}", timeout=deadline)
        login()
        machine.wait_until_succeeds(user + "rshell ping | grep -x pong", timeout=deadline)
        check_portals()
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"work_area\":{\"x\":0,\"y\":36,'", timeout=deadline)
        fresh = json.loads(machine.succeed(user + "rcomp --snapshot"))
        assert fresh["generation"] != generation and not fresh["windows"]
        reloaded = check_appearance()
        assert reloaded["generation"] == 1 and reloaded["highContrast"] is True
        machine.succeed(user + "systemctl --user is-active rcomp-idle.service")
        ${pkgs.lib.optionalString screencast "check_stream(fresh[\"outputs\"][0], 'ac6824')"}
        status, reply = machine.execute(user + f"rcomp --logout {generation} confirm 81")
        assert status != 0 and json.loads(reply)["result"] == "stale_session"
        assert json.loads(machine.succeed(user + "rcomp --snapshot"))["generation"] == fresh["generation"]
        check_files()
        check_agent(True)
        # Wait for the second session to lock itself without a shortcut.
        unlock(fresh["generation"], fresh["outputs"][0]["workspace"], deadline, check_power=True)
    finally:
        print(machine.execute("cat /run/auth-log")[1])
        ${pkgs.lib.optionalString screencast "print(machine.execute('cat /tmp/portal-*-*')[1])"}
        print(machine.execute("ps -u alice -o pid,comm")[1])
        print(machine.execute(user + "rcomp --snapshot")[1])
        print(machine.execute(f"tail -50 {session_log}")[1])
  '';
}
