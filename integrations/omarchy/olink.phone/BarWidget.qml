import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "olink.phone"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  readonly property string executable: "olink"
  property var fields: ["0"]
  readonly property bool online: fields[0] === "1"
  readonly property string reading: !online ? "" : fields[5] ? (fields[5] === "up" ? " ↑" : " ↓") + fields[7] + "%" : Number(fields[2]) >= 0 ? " " + fields[2] + "%" : ""

  FileView {
    path: Quickshell.env("XDG_RUNTIME_DIR") + "/olink/status"
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
    onLoaded: root.fields = text().split("\t")
    onLoadFailed: root.fields = ["0"]
  }

  function run(args) {
    if (action.running) return
    action.command = [root.executable].concat(args)
    action.running = true
  }

  Process {
    id: action
    stderr: StdioCollector { id: errors }
    onExited: function(code) {
      if (code !== 0)
        Quickshell.execDetached(["notify-send", "Olink", errors.text.trim() || "Could not reach your phone"])
      else if (command.length > 2)
        Quickshell.execDetached(["notify-send", "Olink", "Transfer requested. Check your phone."])
    }
  }

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: target.containsDrag ? "Send 󰁝" : "󰄜" + root.reading
    active: target.containsDrag || action.running
    tooltipText: (root.online ? root.fields[1] : "Olink offline") + " · Drop files or click to send · Right-click to control · Middle-click to open"
    onPressed: function(mouseButton) {
      if (mouseButton === Qt.MiddleButton) Quickshell.execDetached([root.executable])
      else root.run([mouseButton === Qt.RightButton ? "cast" : "send"])
    }
  }

  DropArea {
    id: target
    anchors.fill: parent
    keys: ["text/uri-list"]
    onEntered: function(drag) {
      drag.accepted = !action.running && drag.hasUrls && (drag.supportedActions & Qt.CopyAction) !== 0
    }
    onDropped: function(drop) {
      const paths = []
      for (const url of drop.urls) {
        const uri = url.toString()
        if (!uri.startsWith("file:///")) return
        paths.push(decodeURIComponent(uri.substring(7)))
      }
      if (!paths.length || action.running) return
      drop.accept(Qt.CopyAction)
      root.run(["send"].concat(paths))
    }
  }
}
