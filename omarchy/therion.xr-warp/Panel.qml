import QtQuick
import QtQuick.Layouts
import Quickshell
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

// XREAL glasses and xr-warp in the bar: the icon is lit while xr-warp holds
// the screens still, dim while the glasses are plugged in and it is off,
// urgent when something is wrong, and gone while the glasses are unplugged.
// Left click opens the panel; right click recenters (running) or starts it.
Panel {
  id: root
  moduleName: "therion.xr-warp"
  ipcTarget: "therion.xr-warp"
  manageIpc: false

  readonly property color foreground: bar ? bar.foreground : Color.foreground
  readonly property color urgent: bar ? bar.urgent : Color.urgent
  readonly property color dim: Qt.darker(foreground, 1.55)
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family

  // Nerd Font glyphs by codepoint (literals above U+FFFF don't survive every editor).
  readonly property string glyphGlasses: String.fromCodePoint(0xF02AA)   // md-glasses
  readonly property string glyphRecenter: String.fromCodePoint(0xF0349)  // md-crosshairs-gps
  readonly property string glyphLog: String.fromCodePoint(0xF0219)       // md-file-document

  readonly property string st: xr.state
  readonly property var info: xr.status
  readonly property bool live: xr.alive && info !== null
  readonly property bool problem: st === "failed" || st === "adrift" || st === "flat"
  readonly property bool hideWhenUnplugged: setting("hideWhenUnplugged", true) !== false

  readonly property string stateText: strings.t("state." + st)
  readonly property color iconColor: problem ? urgent
    : st === "holding" ? barForeground
    : Qt.darker(barForeground, 1.55)

  // Cursor rows: 0 the start/stop switch, 1 recenter, 2 the log.
  property int rowIndex: 0
  property bool cursorActive: false
  readonly property var rows: [0, 1, 2]

  function rowEnabled(row) {
    if (row === 0) return xr.running ? !xr.busy || st === "starting" : xr.glasses !== null
    if (row === 1) return root.live && st !== "stopping"
    return true
  }

  function moveCursor(dy) {
    cursorActive = true
    var next = rowIndex
    for (var i = 0; i < 3; i++) {
      next = Math.max(0, Math.min(2, next + dy))
      if (rowEnabled(next)) break
    }
    if (rowEnabled(next)) rowIndex = next
  }

  function activate(row) {
    if (!rowEnabled(row)) return
    if (row === 0) xr.running ? xr.stop() : xr.start()
    else if (row === 1) xr.recenter()
    else { root.close(); xr.openLog() }
  }

  function tintName(t) { return t >= 0 && t <= 2 ? strings.t("tint." + t) : "" }

  visible: !(hideWhenUnplugged && st === "off")
  implicitWidth: visible ? button.implicitWidth : 0
  implicitHeight: button.implicitHeight

  onOpenedChanged: if (opened) {
    cursorActive = false
    rowIndex = 0
    xr.refresh()
    Qt.callLater(function() { keyCatcher.forceActiveFocus() })
  }

  Commons.Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  Service {
    id: xr
    settings: root.settings
  }

  // Refreshes "running for" while the panel shows it.
  Timer {
    interval: 1000
    repeat: true
    running: root.opened
    onTriggered: xr.now = Date.now()
  }

  ShellIpc {
    target: root.ipcTarget
    function open(): void { root.open() }
    function close(): void { root.close() }
    function show(): void { root.open() }
    function hide(): void { root.close() }
    function toggle(): void { root.toggle() }
    function start(): string { return xr.start() ? "ok" : "not started: " + xr.state }
    function stop(): string { return xr.stop() ? "ok" : "not running" }
    function recenter(): string { return xr.recenter() ? "ok" : "not running" }
    function status(): string { return xr.summary() }
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    tooltipText: xr.running ? strings.t("tooltip.running").arg(root.stateText)
               : xr.glasses ? strings.t("tooltip.ready").arg(root.stateText)
               : root.stateText
    iconComponent: Component {
      Item {
        Text {
          anchors.centerIn: parent
          textFormat: Text.PlainText
          text: root.glyphGlasses
          color: root.iconColor
          font.family: root.fontFamily
          font.pixelSize: Style.font.icon
          opacity: xr.busy ? 0.6 : 1.0
          Behavior on opacity { NumberAnimation { duration: Style.duration(160); easing.type: Easing.OutCubic } }
        }
      }
    }
    onPressed: function(buttonCode) {
      if (buttonCode === Qt.RightButton) {
        if (xr.running) xr.recenter()
        else xr.start()
      } else if (buttonCode === Qt.MiddleButton) xr.refresh()
      else root.toggle()
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(340))
    contentHeight: panel.fittedContentHeight(column.implicitHeight, Style.space(560))

    PanelKeyCatcher {
      id: keyCatcher
      anchors.fill: parent

      onMoveRequested: function(dx, dy) {
        if (!root.cursorActive) { root.cursorActive = true; if (!root.rowEnabled(root.rowIndex)) root.moveCursor(1); return }
        if (dy !== 0) root.moveCursor(dy)
      }
      onActivateRequested: if (root.cursorActive) root.activate(root.rowIndex)
      onCloseRequested: root.close()
      onTabRequested: function(direction) { root.switchPanel(direction) }
      onTextKey: function(t) {
        if (t === "c" || t === "C") xr.recenter()
        else if (t === "s" || t === "S") root.activate(0)
        else if (t === "l" || t === "L") root.activate(2)
        else if (t === "r" || t === "R") xr.refresh()
      }

      Column {
        id: column
        width: parent.width
        spacing: Style.space(12)

        PanelHero {
          id: hero
          width: parent.width
          title: root.info && root.info.model !== "" ? root.info.model
               : xr.glasses ? xr.glasses.model : strings.t("title")
          meta: root.stateText
          detail: root.live && root.info.output !== "" ? root.info.output
                : xr.glasses ? xr.glasses.name : ""
          foreground: root.foreground
          fontFamily: root.fontFamily
          iconOpacity: xr.running || xr.glasses ? 1.0 : 0.5
          iconComponent: Component {
            Text {
              textFormat: Text.PlainText
              text: root.glyphGlasses
              color: root.problem ? root.urgent : root.foreground
              font.family: root.fontFamily
              font.pixelSize: Style.font.display
            }
          }
          trailingControl: Component {
            ToggleSwitch {
              id: powerSwitch
              checked: xr.running && root.st !== "stopping"
              busy: xr.busy
              enabled: root.rowEnabled(0)
              hasCursor: root.cursorActive && root.rowIndex === 0
              foreground: hero.foreground
              onHovered: function(on) { if (on) { root.cursorActive = true; root.rowIndex = 0 } }
              onToggled: root.activate(0)

              PanelToolTip {
                visible: powerSwitch.containsMouse
                text: xr.running ? strings.t("toggle.stop") : strings.t("toggle.start")
                fontFamily: hero.fontFamily
              }
            }
          }
        }

        PlainText {
          visible: text !== ""
          width: parent.width
          text: root.info && root.info.error !== "" && (root.st === "failed" || root.st === "flat") ? root.info.error
              : !xr.glasses && !xr.running ? strings.t("unplugged.hint") : ""
          color: root.st === "failed" || root.st === "flat" ? root.urgent : root.dim
          font.pixelSize: Style.font.bodySmall
          wrapMode: Text.WordWrap
        }

        PanelSeparator { visible: root.live; foreground: root.foreground }

        Column {
          visible: root.live
          width: parent.width
          spacing: Style.spacing.labelGap

          Pair { label: strings.t("row.screens"); value: root.info ? root.info.screens.join(", ") : "" }
          Pair {
            label: strings.t("row.holding")
            value: !root.info || !root.info.hostRender ? ""
                 : root.info.held === null ? strings.t("value.waiting")
                 : root.info.held ? strings.t("value.yes") : strings.t("value.no")
            urgentValue: root.info !== null && root.info.held === false
          }
          Pair { label: strings.t("row.frames"); value: root.info && root.info.fps >= 0 ? strings.t("value.fps").arg(Commons.I18n.formatNumber(root.info.fps)) : "" }
          Pair { label: strings.t("row.poses"); value: root.info && root.info.posesPerSec >= 0 ? strings.t("value.poses").arg(Commons.I18n.formatNumber(root.info.posesPerSec)) : "" }
          Pair { label: strings.t("row.brightness"); value: root.info && root.info.brightness >= 0 ? strings.t("value.brightness").arg(Commons.I18n.formatNumber(root.info.brightness)) : "" }
          Pair { label: strings.t("row.transparency"); value: root.info ? root.tintName(root.info.tint) : "" }
          Pair {
            label: strings.t("row.buttons")
            value: !root.info ? "" : root.info.buttons ? strings.t("value.on") : strings.t("value.off")
            note: root.info && !root.info.buttons ? root.info.buttonsOff : ""
          }
          Pair { label: strings.t("row.firmware"); value: root.info ? root.info.firmware.split(".").slice(0, 3).join(".") : "" }
          Pair { label: strings.t("row.uptime"); value: root.info ? Model.uptime(root.info.started, xr.now) : "" }
        }

        PanelSeparator { foreground: root.foreground }

        ActionRow {
          width: parent.width
          row: 1
          glyph: root.glyphRecenter
          title: strings.t("recenter.title")
          subtitle: strings.t("recenter.subtitle")
        }

        ActionRow {
          width: parent.width
          row: 2
          glyph: root.glyphLog
          title: strings.t("log.title")
          subtitle: strings.t("log.subtitle")
        }
      }
    }
  }

  component PlainText: Text {
    textFormat: Text.PlainText
    color: root.foreground
    font.family: root.fontFamily
    font.pixelSize: Style.font.body
  }

  // A label on the left and its value on the right, with an optional note under them.
  component Pair: Column {
    id: pair
    property string label: ""
    property string value: ""
    property string note: ""
    property bool urgentValue: false
    visible: value !== ""
    width: parent ? parent.width : 0
    spacing: Style.space(2)

    RowLayout {
      width: parent.width
      spacing: Style.space(8)
      PlainText {
        Layout.fillWidth: true
        text: pair.label
        color: root.dim
        font.pixelSize: Style.font.bodySmall
        elide: Text.ElideRight
      }
      PlainText {
        Layout.maximumWidth: pair.width * 0.6
        text: pair.value
        color: pair.urgentValue ? root.urgent : root.foreground
        font.pixelSize: Style.font.bodySmall
        font.bold: true
        elide: Text.ElideRight
        horizontalAlignment: Text.AlignRight
      }
    }

    PlainText {
      visible: pair.note !== ""
      width: parent.width
      text: pair.note
      color: root.dim
      font.pixelSize: Style.font.caption
      wrapMode: Text.WordWrap
    }
  }

  component ActionRow: CursorSurface {
    id: actionRow
    property int row: 0
    property string glyph: ""
    property string title: ""
    property string subtitle: ""

    enabled: root.rowEnabled(row)
    opacity: enabled ? 1.0 : 0.45
    hasCursor: root.cursorActive && root.rowIndex === row && enabled
    foreground: root.foreground
    implicitHeight: actionContent.implicitHeight + Style.spacing.rowPaddingX

    MouseArea {
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: actionRow.enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
      onEntered: if (actionRow.enabled) { root.cursorActive = true; root.rowIndex = actionRow.row }
      onClicked: root.activate(actionRow.row)
    }

    RowLayout {
      anchors.left: parent.left
      anchors.right: parent.right
      anchors.verticalCenter: parent.verticalCenter
      anchors.leftMargin: Style.space(10)
      anchors.rightMargin: Style.space(10)
      spacing: Style.space(8)

      PlainText {
        text: actionRow.glyph
        font.pixelSize: Style.font.icon
        Layout.alignment: Qt.AlignVCenter
      }

      ColumnLayout {
        id: actionContent
        Layout.fillWidth: true
        spacing: Style.space(1)

        PlainText { Layout.fillWidth: true; text: actionRow.title; elide: Text.ElideRight }
        PlainText {
          Layout.fillWidth: true
          text: actionRow.subtitle
          color: root.dim
          font.pixelSize: Style.font.caption
          wrapMode: Text.WordWrap
        }
      }
    }
  }
}
