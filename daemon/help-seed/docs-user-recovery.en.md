---
title: Recover from the live media
source: https://os.vasak.net.ar/en/docs/user/recovery/
---

When VasakOS no longer boots, roll back to an earlier snapshot from the install USB — encrypted disks included.

> **Does the system still boot?** Then you don't need this. Rolling back to a snapshot from
> the running desktop is in [Updating and rolling back](/en/docs/user/updating/). This guide
> is for when **nothing boots anymore** and the only way in is the install USB.

VasakOS keeps automatic snapshots of your system before every update. If an update leaves the
machine unable to boot, you can roll back to the previous snapshot from the live media with a
single guided tool — no commands to type by hand.

## What you'll need

- The VasakOS install USB (the same one you installed with).
- If your disk is encrypted, its **passphrase**. The recovery tool asks for it, and without
  it the disk can't be opened.

## Step by step

1. **Boot from the install USB.** Plug the USB in and turn the machine on choosing to boot
   from it (usually F12, F2 or Del at power-on, depending on the board).

2. **Open a terminal** on the live media.

3. **Run the recovery tool:**

   ```bash
   sudo vasak-recuperar
   ```

4. **Follow the prompts.** The tool does on its own what used to be done by hand:

   - **Finds your installation** on the disks and shows it for you to pick. If you have more
     than one disk, you choose which one to recover.
   - **If the disk is encrypted**, it asks for the passphrase and unlocks it. Encrypted
     (LUKS) installs are covered — nothing extra needed.
   - **Lists the saved snapshots**, with their dates, so you choose which one to return to.
     It's usually the last one from before the problem appeared.
   - **Rolls back to that snapshot** once you confirm.
   - **Leaves booting whole**: it restores the kernel and rebuilds the boot menu. This last
     step is what prevents the worst outcome — a system that boots but with no network and no
     graphics — which is why the tool does it for you.

5. **Reboot and remove the USB.** The machine boots into the snapshot you chose, the way it
   was before the update that broke it.

## What you don't lose

Rolling back to a snapshot doesn't delete your data: a snapshot is a point to return to, and
the current state is kept as one more snapshot. If you picked the wrong snapshot, you can run
the recovery again and choose another.

If something fails partway through, the tool unmounts everything and closes the encrypted disk
before exiting: it won't leave your system half-touched.

## If recovery can't find the installation

It can happen on disks with an unusual layout. In that case the manual path, step by step, is
in the `vasak-desktop-settings` repository docs (`docs/volver-atras.md`, "Si nada arranca"
section). If you got that far, it's also a good moment to
[report the problem](/en/docs/user/report-bugs/): autodetection should have worked.
