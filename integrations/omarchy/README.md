# Olink for the Omarchy bar

Install a build of Olink that supports `olink send`. From this checkout, run

```sh
mkdir -p ~/.config/omarchy/plugins
cp -r integrations/omarchy/olink.phone ~/.config/omarchy/plugins/
omarchy-shell shell rescanPlugins
omarchy plugin enable olink.phone --before omarchy.tray
```

Click the phone icon to pick files, or drop local files and folders onto it.
Right-click to start phone control. Middle-click opens Olink.
The widget shows battery percentage and transfer progress while connected.
It reads the current session's private runtime status file and starts no polling process.

The phone must be connected before sending. Dropping files requests a transfer
immediately. The originals stay in place. If the phone is offline, Olink reports
the error and does not queue a transfer for a later connection.

The widget uses the Olink executable on the shell's PATH. For a user-local
installation, change the `executable` property in the installed BarWidget.qml
to the full path of the binary.
