// Which QtQuick.Controls style a theme gets.
//
// Header-only for the reason logging.h gives: the executable and tst_wdm both need it.

#pragma once

#include <algorithm>

#include <QFileInfo>
#include <QQmlEngine>
#include <QString>
#include <QtGlobal>

namespace wdm {

/// Plasma's own style, from qqc2-desktop-style.
inline constexpr const char *kPlasmaStyle = "org.kde.desktop";

/// Have themes look like Plasma where its style is installed, and like Qt's Basic
/// where it is not. An administrator's own QT_QUICK_CONTROLS_STYLE stays.
///
/// Qt does not fall back by itself: with a style that is not installed, every
/// `import QtQuick.Controls` is an error, and the theme does not load.
///
/// The environment, because the call for it is in a library that nothing else here
/// needs. Qt reads it when it first resolves QtQuick.Controls, so this has to come
/// before the engine loads a theme.
inline void chooseControlsStyle(const QQmlEngine &engine) {
    if (!qEnvironmentVariableIsEmpty("QT_QUICK_CONTROLS_STYLE")) {
        return;
    }
    const QStringList paths = engine.importPathList();
    const bool installed = std::any_of(paths.begin(), paths.end(), [](const QString &path) {
        return QFileInfo::exists(path + QStringLiteral("/org/kde/desktop/qmldir"));
    });
    qputenv("QT_QUICK_CONTROLS_STYLE", installed ? kPlasmaStyle : "Basic");
}

} // namespace wdm
