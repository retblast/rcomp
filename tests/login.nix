# Supply the same two R-suite packages as the desktop configuration.
{
  pkgs ? import <nixpkgs> { },
  shellPackage ? pkgs.rshell,
  terminalPackage ? pkgs.rterm,
}:
pkgs.testers.runNixOSTest {
  name = "rcomp-login";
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
      };
      users.users.alice = {
        isNormalUser = true;
        uid = 1000;
      };
      services.getty.autologinUser = "alice";
      virtualisation = {
        memorySize = 3072;
        cores = 4;
        qemu.options = [ "-vga none -device virtio-gpu-pci" ];
      };
      programs.bash.loginShellInit = ''
        if [ "$(tty)" = /dev/tty1 ] && [ "$USER" = alice ]; then
          entry=${desktop}/share/wayland-sessions/rcomp.desktop
          launcher=$(sed -n 's/^Exec=//p' "$entry")
          exec "$launcher" >"$HOME/session.log" 2>&1
        fi
      '';
    };
  testScript = ''
    import json
    from datetime import timedelta

    machine.start()
    machine.wait_for_unit("multi-user.target")
    user = "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=rcomp-0 "
    deadline = timedelta(seconds=45)
    try:
        machine.wait_until_succeeds(user + "rshell ping | grep -x pong", timeout=deadline)
        machine.succeed("pgrep -u alice -x rcomp")
        machine.succeed("test $(pgrep -u alice -x 'rshell|[.]rshell-wrapped' | wc -l) = 1")
        machine.succeed("grep -E 'KMS selected /dev/dri/card[0-9]+ on seat0' /home/alice/session.log")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"work_area\":{\"x\":0,\"y\":36,'", timeout=deadline)
        state = json.loads(machine.succeed(user + "rcomp --snapshot"))
        assert len(state["outputs"]) == 1
        assert not state["windows"]
        machine.send_key("meta_l-ret")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -i rterm", timeout=deadline)
        terminal, = json.loads(machine.succeed(user + "rcomp --snapshot"))["windows"]
        assert terminal["app_id"] == "rterm" and terminal["focused"] and terminal["visible"]
        machine.send_key("meta_l-q")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"windows\":[]'", timeout=deadline)
        # Leave a client open to check teardown when the session ends.
        machine.send_key("meta_l-ret")
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -i rterm", timeout=deadline)
        previous = machine.succeed("pgrep -u alice -x 'rcomp|rshell|[.]rshell-wrapped|rterm|[.]rterm-wrapped'").split()
        assert len(previous) == 3
        generation = state["generation"]
        reply = machine.succeed(user + f"rcomp --logout {generation} confirm 80")
        assert json.loads(reply)["result"] == "applied"
        for pid in previous:
            machine.wait_until_succeeds(f"test ! -d /proc/{pid}", timeout=deadline)
        machine.wait_until_succeeds(user + "rshell ping | grep -x pong", timeout=deadline)
        machine.wait_until_succeeds(user + "rcomp --snapshot | grep -F '\"work_area\":{\"x\":0,\"y\":36,'", timeout=deadline)
        fresh = json.loads(machine.succeed(user + "rcomp --snapshot"))
        assert fresh["generation"] != generation and not fresh["windows"]
        status, reply = machine.execute(user + f"rcomp --logout {generation} confirm 81")
        assert status != 0 and json.loads(reply)["result"] == "stale_session"
        assert json.loads(machine.succeed(user + "rcomp --snapshot"))["generation"] == fresh["generation"]
    finally:
        print(machine.execute("ps -u alice -o pid,comm")[1])
        print(machine.execute(user + "rcomp --snapshot")[1])
        print(machine.execute("tail -50 /home/alice/session.log")[1])
  '';
}
