---
title: Vasak Store won't load: pacman IncludePath error
source: https://os.vasak.net.ar/en/docs/user/store-repository-error/
---

Fix a blank Vasak Store caused by pacman's IncludePath error: disable the misconfigured repository and check for updates again.

If **Vasak Store does not load anything**, looks blank or shows no applications, and pacman
reports the following error, this guide shows you how to get it working again:

```text
error: config file IncludePath could not be read: No such file or directory
```

In this case, a **misconfigured repository** uses `Include` to point to a mirror list that
does not exist. Pacman cannot read that configuration, which prevents the store from
loading. The screenshots show the repository as `repo-name`, with the placeholder values
`ServerName` and `IncludePath`; the name and path on your system may be different.

![Terminal showing the pacman error that IncludePath cannot be read because the file does not exist](https://i.postimg.cc/FzSYFwdc/01-error-pacman.jpg)

## 1. Open the Repositories section

Open **Vasak Store** and select **Repositories** in the top bar.

![Vasak Store with the Repositorios tab highlighted in the top bar](https://i.postimg.cc/909DXsRL/02-abrir-repositorios.jpg)

## 2. Disable the misconfigured repository

Find the repository that contains the incorrect `Include` path. In this example, it is
`repo-name`. Turn off its switch to disable it, then enter your password when the system
asks for it to authorize the change. Its status should be **Inactive**.

Disable only the repository related to the error. **This does not uninstall any packages or
applications**: the repository simply stops offering its packages and updates.

![The repo-name repository disabled in Vasak Store, showing its ServerName and IncludePath values](https://i.postimg.cc/1XF8RbnW/03-desactivar-repositorio.jpg)

### If the repository does not appear in the list

Current versions of Vasak Store can hide entries with placeholder values such as `ServerName`
and `IncludePath`. In that case, open `/etc/pacman.conf` as an administrator and find the
`[repo-name]` section. Comment out that block by adding `#` at the beginning of its lines;
for this example, it should look like this:

```conf
#[repo-name]
#Server = ServerName
#Include = IncludePath
```

If the block contains more lines, comment out those belonging to that repository too. Do not
change any other sections. Save the file and continue with the next step.

## 3. Check for updates again

Open **Updates** and click **Check again**. Wait for the check to finish: the store should
then display its content again.

![Vasak Store Updates section with the Comprobar de nuevo button highlighted](https://i.postimg.cc/SQY2GYT0/04-comprobar-actualizaciones.png)
