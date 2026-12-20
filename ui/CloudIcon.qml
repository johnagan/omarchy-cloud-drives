import QtQuick
import QtQuick.Shapes
import qs.Commons
import qs.Commons as Commons

// Cloud-and-drive outline icon following the active theme: full strength when healthy,
// dimmed when idle, crossed out while working offline, spinner while files move,
// and a small urgent dot when something needs attention.
Item {
  id: root

  property real iconSize: Style.font.icon
  property color color: Commons.Color.foreground
  property string fontFamily: Style.font.family
  property bool active: false
  // Chosen, not a fault: drawn at full strength, unlike the faded cloud of a missing network,
  // and from the moment it's chosen, even with something still finishing
  property bool offline: false
  property bool busy: false
  property bool attention: false
  // Off while nobody can see it (a closed panel), so the spinner doesn't keep ticking
  property bool animate: true

  readonly property real glyphSize: Math.round(iconSize * 1.25)

  width: glyphSize
  height: glyphSize
  implicitWidth: glyphSize
  implicitHeight: glyphSize

  Item {
    id: iconCanvas
    anchors.centerIn: parent
    width: root.glyphSize
    height: root.glyphSize
    opacity: root.offline ? 1.0 : (root.busy ? (root.active ? 0.5 : 0.35) : (root.active ? 1.0 : 0.65))
    Behavior on opacity { NumberAnimation { duration: Style.duration(150) } }

    Shape {
      anchors.fill: parent
      preferredRendererType: Shape.CurveRenderer
      transform: Scale {
        xScale: iconCanvas.width / 24
        yScale: iconCanvas.height / 24
      }

      // Outline cloud opening cleanly around the drive cylinder in the bottom-right
      ShapePath {
        fillColor: "transparent"
        strokeColor: root.color
        strokeWidth: 2.0
        capStyle: ShapePath.RoundCap
        joinStyle: ShapePath.RoundJoin
        PathSvg {
          path: "M 9.6 16.4 L 6.3 16.4 C 3.8 16.4 1.8 14.5 1.8 12.1 C 1.8 9.9 3.4 8.1 5.6 7.8 C 6.2 4.7 8.9 2.4 12.2 2.4 C 15.8 2.4 18.8 5.2 19.0 8.8 C 21.0 9.2 22.3 10.8 22.3 12.6"
        }
      }

      // Stacked drive / disk cylinder (top rim)
      ShapePath {
        fillColor: "transparent"
        strokeColor: root.color
        strokeWidth: 1.9
        capStyle: ShapePath.RoundCap
        joinStyle: ShapePath.RoundJoin
        PathSvg {
          path: "M 12.5 15.0 A 4.6 1.85 0 1 0 21.7 15.0 A 4.6 1.85 0 1 0 12.5 15.0 Z"
        }
      }

      // Drive cylinder sides + middle & bottom platters
      ShapePath {
        fillColor: "transparent"
        strokeColor: root.color
        strokeWidth: 1.9
        capStyle: ShapePath.RoundCap
        joinStyle: ShapePath.RoundJoin
        PathSvg {
          path: "M 12.5 15.0 L 12.5 20.1 A 4.6 1.85 0 0 0 21.7 20.1 L 21.7 15.0 M 12.5 17.6 A 4.6 1.85 0 0 0 21.7 17.6"
        }
      }

      // Diagonal slash when working offline
      ShapePath {
        fillColor: "transparent"
        strokeColor: root.offline ? root.color : "transparent"
        strokeWidth: 2.0
        capStyle: ShapePath.RoundCap
        PathSvg {
          path: "M 3.2 3.2 L 20.8 20.8"
        }
      }
    }
  }

  Spinner {
    visible: root.busy
    spinning: root.busy && root.animate
    anchors.centerIn: parent
    // In the corner while offline: over the cloud it would read as files moving
    anchors.horizontalCenterOffset: root.offline ? root.iconSize * 0.55 : 0
    anchors.verticalCenterOffset: root.offline ? root.iconSize * 0.3 : 0
    font.family: root.fontFamily
    font.pixelSize: root.iconSize * (root.offline ? 0.5 : 0.8)
  }

  Rectangle {
    visible: root.attention
    width: Math.max(4, root.iconSize * 0.32)
    height: width
    radius: width / 2
    color: Commons.Color.urgent
    anchors.right: parent.right
    anchors.top: parent.top
    anchors.rightMargin: -width * 0.15
  }
}
