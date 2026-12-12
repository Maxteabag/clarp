Pod Desktop for Windows x64

Extract the entire ZIP. For portable use, run pod-desktop.exe.
For the Start menu, notifications and pod:// links, open PowerShell in
the extracted folder and run

    .\install-pod-windows.ps1

This installs for your account under %LOCALAPPDATA%\Programs\Pod Desktop
and sets Pod Desktop as your per-user pod:// handler. Close Pod Desktop
and rerun the installer to update. The files are unsigned. Follow your
organization's policy for running downloaded software.

Open Organization > Connect and enter your organization's domain under
Add Managed Host. Complete Entra sign-in in the default browser. Keep
Pod Desktop open for the loopback redirect. Once the organization HTTPS
address is configured, pod://sso starts sign-in for that organization.
A pod://org-join link fills in the invite. Review it and click Join Organization.

Embedded HTML previews use Microsoft Edge WebView2 Runtime. External
browser links work independently. Video playback inside the app requires
a compatible x64 libmpv-2.dll beside the executable. The ZIP excludes it.
Settings and cached data live in your Windows profile under
%LOCALAPPDATA%\Pod\Desktop. Default credentials use Windows Data Protection.
