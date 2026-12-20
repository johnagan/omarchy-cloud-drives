import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

// Browse a cloud drive's folders and choose which are included/excluded for stream or sync.
Item {
  id: root

  property var service: null
  property string remote: ""
  property string driveLabel: remote
  property color foreground: Commons.Color.foreground
  property string fontFamily: Style.font.family
  property string home: ""

  property string path: ""
  property var dirs: []
  property bool loading: false
  property string error: ""
  property string folderMode: "all"
  property var selection: []
  property bool submitting: false

  signal done()
  signal cancelled()

  readonly property color dim: Qt.darker(foreground, 1.6)
  readonly property var crumbs: path === "" ? [] : path.split("/")
  readonly property string folderName: crumbs.length > 0 ? crumbs[crumbs.length - 1] : driveLabel
  readonly property bool atRoot: path === ""

  implicitHeight: col.implicitHeight

  function open(remoteName, label) {
    remote = remoteName
    driveLabel = label || remoteName
    var d = service ? service.driveByName(remoteName) : null
    folderMode = (d && d.folderMode) ? d.folderMode : "all"
    selection = (d && d.folderSelection ? d.folderSelection.slice() : [])
    navigate("")
  }

  function navigate(newPath) {
    path = newPath
    loading = true
    error = ""
    dirs = []
    var requested = newPath
    service.request("browse", { remote: remote, path: newPath }, function(ok, data, err) {
      if (requested !== root.path) return
      root.loading = false
      if (!ok) {
        root.error = err
        return
      }
      root.dirs = data.dirs || []
    })
  }

  function isSelected(p) {
    return selection.indexOf(p) !== -1
  }

  function toggle(p) {
    if (p === "") return
    if (folderMode === "all") folderMode = "include"
    var next = selection.slice()
    var idx = next.indexOf(p)
    if (idx >= 0) next.splice(idx, 1)
    else next.push(p)
    var cleaned = []
    for (var i = 0; i < next.length; i++) {
      var s = next[i]
      var covered = false
      for (var j = 0; j < cleaned.length; j++) {
        if (s === cleaned[j] || s.indexOf(cleaned[j] + "/") === 0) { covered = true; break }
      }
      if (!covered) {
        cleaned = cleaned.filter(function(c) { return c !== s && c.indexOf(s + "/") !== 0 })
        cleaned.push(s)
      }
    }
    cleaned.sort()
    selection = cleaned
  }

  function apply() {
    submitting = true
    service.setDriveFolders(remote, folderMode, selection, function(ok) {
      root.submitting = false
      if (ok) root.done()
    })
  }

  ColumnLayout {
    id: col
    width: parent.width
    spacing: Style.space(10)

    RowLayout {
      Layout.fillWidth: true
      spacing: Style.space(8)

      Button {
        iconText: "󰁍"
        text: "Back"
        fontFamily: root.fontFamily
        fontSize: Style.font.caption
        foreground: root.foreground
        bordered: true
        onClicked: root.cancelled()
      }

      Text {
        Layout.fillWidth: true
        text: "Folders in " + root.driveLabel
        font.family: root.fontFamily
        font.pixelSize: Style.font.bodySmall
        font.bold: true
        color: root.foreground
        elide: Text.ElideRight
      }
    }

    Text {
      Layout.fillWidth: true
      textFormat: Text.PlainText
      text: "Pick folders to include in or exclude from streaming and sync for this cloud."
      font.family: root.fontFamily
      font.pixelSize: Style.font.caption
      color: root.dim
      wrapMode: Text.WordWrap
    }

    RowLayout {
      Layout.fillWidth: true
      spacing: Style.space(6)

      Button {
        Layout.fillWidth: true
        text: "All"
        selected: root.folderMode === "all"
        fontFamily: root.fontFamily
        fontSize: Style.font.caption
        foreground: root.foreground
        bordered: true
        onClicked: root.folderMode = "all"
      }

      Button {
        Layout.fillWidth: true
        text: "Include only"
        selected: root.folderMode === "include"
        fontFamily: root.fontFamily
        fontSize: Style.font.caption
        foreground: root.foreground
        bordered: true
        onClicked: root.folderMode = "include"
      }

      Button {
        Layout.fillWidth: true
        text: "Exclude"
        selected: root.folderMode === "exclude"
        fontFamily: root.fontFamily
        fontSize: Style.font.caption
        foreground: root.foreground
        bordered: true
        onClicked: root.folderMode = "exclude"
      }
    }

    Text {
      Layout.fillWidth: true
      textFormat: Text.PlainText
      text: {
        if (root.folderMode === "all") return "All folders are included."
        if (root.selection.length === 0)
          return root.folderMode === "include"
                 ? "No folders selected yet — all folders are included."
                 : "No folders excluded yet — all folders are included."
        if (root.folderMode === "include") return "Included: " + root.selection.join(", ")
        return "Excluded: " + root.selection.join(", ")
      }
      font.family: root.fontFamily
      font.pixelSize: Style.font.caption
      color: root.folderMode === "all" ? root.dim : Commons.Color.accent
      wrapMode: Text.WordWrap
    }

    Flow {
      Layout.fillWidth: true
      spacing: Style.space(2)

      Button {
        text: root.driveLabel
        iconText: "󰋊"
        fontFamily: root.fontFamily
        fontSize: Style.font.caption
        foreground: root.atRoot ? Commons.Color.accent : root.foreground
        bordered: false
        onClicked: root.navigate("")
      }

      Repeater {
        model: root.crumbs.length

        Row {
          required property int index
          spacing: Style.space(2)

          Text {
            anchors.verticalCenter: parent.verticalCenter
            text: "›"
            color: root.dim
            font.family: root.fontFamily
            font.pixelSize: Style.font.caption
          }

          Button {
            text: root.crumbs[index]
            fontFamily: root.fontFamily
            fontSize: Style.font.caption
            foreground: index === root.crumbs.length - 1 ? Commons.Color.accent : root.foreground
            bordered: false
            onClicked: root.navigate(root.crumbs.slice(0, index + 1).join("/"))
          }
        }
      }
    }

    Button {
      visible: !root.atRoot
      Layout.fillWidth: true
      iconText: root.isSelected(root.path) ? "󰄬" : "󰄱"
      text: (root.isSelected(root.path) ? "Selected: " : "Select ") + root.folderName
      fontFamily: root.fontFamily
      fontSize: Style.font.caption
      foreground: root.foreground
      bordered: true
      onClicked: root.toggle(root.path)
    }

    BorderSurface {
      Layout.fillWidth: true
      implicitHeight: Math.min(Style.space(220), Math.max(Style.space(60), listCol.implicitHeight + Style.space(8)))
      radius: Style.cornerRadius
      color: Qt.rgba(1, 1, 1, 0.03)
      borderSpec: Border.controlSpec("normal", root.foreground, Commons.Color.accent)

      Flickable {
        id: listFlick
        anchors.fill: parent
        anchors.margins: Style.space(4)
        contentWidth: width
        contentHeight: listCol.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        interactive: contentHeight > height
        ScrollBar.vertical: ScrollBar { policy: ScrollBar.AsNeeded }

        Column {
          id: listCol
          width: listFlick.width

          Text {
            visible: root.loading || root.error !== "" || (root.dirs.length === 0)
            width: parent.width
            padding: Style.space(8)
            textFormat: Text.PlainText
            text: root.loading ? "Loading folders…" : (root.error !== "" ? root.error : "No subfolders here")
            color: root.error !== "" ? Commons.Color.urgent : root.dim
            font.family: root.fontFamily
            font.pixelSize: Style.font.caption
            wrapMode: Text.WordWrap
          }

          Repeater {
            model: root.loading ? [] : root.dirs

            CursorSurface {
              required property var modelData
              width: listCol.width
              implicitHeight: Style.space(30)
              hasCursor: rowMouse.containsMouse

              MouseArea {
                id: rowMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.navigate(modelData.path)
              }

              RowLayout {
                anchors {
                  fill: parent
                  leftMargin: Style.space(4)
                  rightMargin: Style.space(6)
                }
                spacing: Style.space(6)

                Button {
                  iconText: root.isSelected(modelData.path) ? "󰄬" : "󰄱"
                  text: ""
                  tooltipText: root.folderMode === "exclude" ? "Exclude this folder" : "Include this folder"
                  horizontalPadding: Style.space(4)
                  verticalPadding: Style.space(2)
                  fontFamily: root.fontFamily
                  fontSize: Style.font.caption
                  foreground: root.isSelected(modelData.path) ? Commons.Color.accent : root.foreground
                  bordered: false
                  onClicked: root.toggle(modelData.path)
                }

                Text {
                  Layout.fillWidth: true
                  textFormat: Text.PlainText
                  text: modelData.name
                  color: root.foreground
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.bodySmall
                  elide: Text.ElideRight
                }

                Text {
                  text: "󰅂"
                  color: rowMouse.containsMouse ? Commons.Color.accent : root.dim
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.caption
                }
              }
            }
          }
        }
      }
    }

    RowLayout {
      Layout.fillWidth: true
      spacing: Style.space(8)

      Button {
        text: "Cancel"
        fontFamily: root.fontFamily
        fontSize: Style.font.caption
        foreground: root.foreground
        bordered: false
        onClicked: root.cancelled()
      }

      Item { Layout.fillWidth: true }

      Button {
        text: root.submitting ? "Saving…" : "Save"
        iconText: "󰄬"
        fontFamily: root.fontFamily
        fontSize: Style.font.caption
        foreground: root.foreground
        bordered: true
        enabled: !root.submitting
        onClicked: root.apply()
      }
    }
  }
}
