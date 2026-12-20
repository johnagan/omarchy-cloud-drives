import QtQuick

// Renders a provider's official brand SVG logo when available, falling back to a Nerd Font glyph.
Item {
  id: root

  property string providerId: ""
  property string glyph: "󰅟"
  property color color: "#A0A0A0"
  property string fontFamily: ""
  property real iconSize: 18

  readonly property string asset: {
    if (providerId === "drive") return "google-drive.svg"
    if (providerId === "fastmail") return "fastmail.svg"
    return ""
  }

  implicitWidth: iconSize
  implicitHeight: iconSize

  Image {
    anchors.centerIn: parent
    visible: root.asset !== ""
    width: root.iconSize * (root.providerId === "drive" ? 1.0 : 0.92)
    height: width
    source: root.asset !== "" ? Qt.resolvedUrl("../assets/" + root.asset) : ""
    sourceSize.width: Math.round(width * 2)
    sourceSize.height: Math.round(height * 2)
    fillMode: Image.PreserveAspectFit
    smooth: true
    mipmap: true
  }

  Text {
    anchors.centerIn: parent
    visible: root.asset === ""
    text: root.glyph
    color: root.color
    font.family: root.fontFamily
    font.pixelSize: root.iconSize
  }
}
