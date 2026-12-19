import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

Panel {
  id: root
  moduleName: "johnagan.cloud-drives"
  ipcTarget: "johnagan.cloud-drives"
  manageIpc: false

  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground
  readonly property color urgent: bar ? bar.urgent : Commons.Color.urgent
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family
  // The plugin's root folder, wherever it was installed (copy, symlink or git clone)
  readonly property string pluginDir: decodeURIComponent(String(Qt.resolvedUrl("..")).replace(/^file:\/\//, "")).replace(/\/$/, "")

  // The theme has no green or amber, so these muted tones sit next to Commons.Color.urgent
  readonly property color statusColor: root.service.statusState === "error" ? root.urgent
                                       : (root.service.statusState === "online" ? "#6fa96f" : "#c9a24a")

  readonly property string barTooltipText: {
    if (!root.service.connected) return "Clouds: " + (root.service.startError || "starting…")
    if (root.service.actionFailed && root.service.lastError !== "") return "Clouds: " + root.service.lastError
    if (!root.service.hasDrives) return "Clouds: click to connect a drive"
    var t = "Clouds: " + root.service.statusText
    if (root.service.transfers.count > 0 && root.service.transfers.speed > 0) t += " · " + Model.formatSpeed(root.service.transfers.speed)
    if (root.service.summary.attention > 0) t += " · " + root.service.summary.attention + " need attention"
    return t
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  // While the panel stays open, guacd keeps looking at the engine every few seconds; it
  // goes back to a slower pace a while after the last touch (LOOKING in the daemon)
  Timer {
    interval: 2 * 60 * 1000
    repeat: true
    running: root.opened
    onTriggered: root.service.touch()
  }

  onOpenedChanged: if (opened) {
    root.service.touch()
    var view = root.panelView()
    if (view) view.resetScroll()
    Qt.callLater(function() { if (panel.loadedContent) panel.loadedContent.forceActiveFocus() })
  }

  // One connection to guacd for the widget on every screen: the plugin's service, which
  // Omarchy starts once. A shell without it, or a preview with no bar, gets this widget's own,
  // which stays idle while the shared one exists.
  readonly property var sharedService: root.bar && root.bar.shell && typeof root.bar.shell.serviceFor === "function"
                                       ? root.bar.shell.serviceFor("johnagan.cloud-drives") : null
  readonly property var service: sharedService || ownService

  Service {
    id: ownService
    pluginDir: root.sharedService ? "" : root.pluginDir
  }

  // The panel's content, built the first time the panel opens on this screen: null until then
  function panelView() {
    return panel.loadedContent ? panel.loadedContent.view : null
  }

  function openView(name) {
    root.open()
    var catcher = panel.ensureContent()
    if (catcher) catcher.view.showView(name)
  }

  IpcHandler {
    target: root.ipcTarget
    function open(): void { root.open() }
    function close(): void { root.close() }
    function toggle(): void { root.toggle() }
    function add(): void { root.openView("add") }
    function settings(): void { root.openView("settings") }
    function syncAll(): string { root.service.syncNow(""); return "ok" }
    function streamAll(): string { root.service.streamAll(true); return "ok" }
    function workOffline(on: bool): string { root.service.setWorkOffline(on); return "ok" }
    function status(): string {
      return JSON.stringify({ connected: root.service.connected, summary: root.service.summary, text: root.service.statusText })
    }
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    tooltipText: root.barTooltipText

    iconComponent: Component {
      Item {
        anchors.fill: parent

        CloudIcon {
          anchors.centerIn: parent
          iconSize: Style.bar.iconFont
          color: root.statusColor
          fontFamily: root.fontFamily
          active: root.service.statusState === "online"
          offline: root.service.workOffline
          // Only while files move: a sync of every folder every few minutes would otherwise
          // keep it spinning most of the day for syncs that find nothing to copy
          busy: root.service.moving
          attention: root.service.attention
        }
      }
    }

    onPressed: function(buttonCode) {
      if (buttonCode === Qt.RightButton) root.service.syncNow("")
      else if (buttonCode === Qt.MiddleButton) root.service.toggleCloud()
      else root.toggle()
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: panel.loadedContent
    contentWidth: panel.fittedContentWidth(Style.space(430))
    contentHeight: panel.fittedContentHeight(root.panelView() ? root.panelView().preferredHeight : 0, Style.space(620))

    // Built on first open, not on every screen at startup: built ahead, a panel on each screen
    // would redo its rows for every state the daemon sends, opened or not
    content: PanelKeyCatcher {
      id: keyCatcher
      readonly property alias view: content
      anchors.fill: parent
      onCloseRequested: {
        if (content.currentView === "log") content.showView("settings")
        else if (content.currentView !== "drives") content.showView("drives")
        else root.close()
      }
      onTabRequested: function(direction) { root.switchPanel(direction) }
      onMoveRequested: function(dx, dy) { if (dy !== 0) content.scrollBy(dy) }
      onTextKey: function(t) {
        if (content.currentView !== "drives") return
        var k = t.toLowerCase()
        if (k === "a") content.showView("add")
        else if (k === "s") content.showView("settings")
        else if (k === "r") root.service.syncNow("")
        else if (k === "m") root.service.toggleCloud()
        else if (k === "o") root.service.openPath(root.service.cloudRoot)
      }

      PanelContent {
        id: content
        anchors.fill: parent
        service: root.service
        foreground: root.foreground
        urgent: root.urgent
        fontFamily: root.fontFamily
        statusColor: root.statusColor
        // Through the fade-out too, while the window is still mapped
        animate: panel.visible
      }
    }
  }
}
