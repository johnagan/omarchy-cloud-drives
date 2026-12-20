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
    switch (providerId) {
      case "drive":       return "google-drive.svg"
      case "fastmail":    return "fastmail.svg"
      case "iclouddrive": return "icloud.svg"
      case "onedrive":    return "onedrive.svg"
      case "dropbox":     return "dropbox.svg"
      case "umbrel":      return "umbrel.svg"
      case "nextcloud":   return "nextcloud.svg"
      case "s3":          return "s3.svg"
      case "box":         return "box.svg"
      case "pcloud":      return "pcloud.svg"
      case "protondrive": return "proton-drive.svg"
      default:            return ""
    }
  }

  // Optically balance full-bleed circular/cylindrical marks against open silhouettes
  readonly property real opticalScale: {
    if (providerId === "fastmail" || providerId === "s3") return 0.9
    if (providerId === "nextcloud" || providerId === "box" || providerId === "onedrive"
        || providerId === "pcloud" || providerId === "iclouddrive" || providerId === "umbrel") return 1.04
    return 0.96
  }

  implicitWidth: iconSize
  implicitHeight: iconSize

  Image {
    anchors.centerIn: parent
    visible: root.asset !== ""
    width: Math.round(root.iconSize * root.opticalScale)
    height: width
    source: root.asset !== "" ? Qt.resolvedUrl("../assets/" + root.asset) : ""
    sourceSize.width: Math.ceil(width * Math.max(2, Screen.devicePixelRatio || 2))
    sourceSize.height: Math.ceil(height * Math.max(2, Screen.devicePixelRatio || 2))
    fillMode: Image.PreserveAspectFit
    smooth: true
    mipmap: true
  }

  Text {
    anchors.centerIn: parent
    visible: root.asset === ""
    textFormat: Text.PlainText
    text: root.glyph
    color: root.color
    font.family: root.fontFamily
    font.pixelSize: Math.round(root.iconSize * 0.92)
  }
}
