#include "platform/DesktopPresence.h"
#include "app/PairSidebarSmokeCheck.h"
#include "app/ReadyReplySmokeCheck.h"
#include "app/KeyboardSmokeCheck.h"
#include "../research/DesktopResearch.h"
#include "app/VoiceViewportSmokeCheck.h"
#include "app/TranscriptScrollSmokeCheck.h"
#include "app/AppController.h"
#include "app/DesktopPalette.h"
#include "app/MemoryDiagnostics.h"
#include "app/StallMonitor.h"
#include "platform/DesktopIntegration.h"

#include <QApplication>
#include <QCommandLineParser>
#include <QSettings>
#include <QIcon>
#include <QFont>
#include <QImage>
#include <QJsonArray>
#include <QJsonObject>
#include <QJsonDocument>
#include <QSaveFile>
#include <QCryptographicHash>
#include <QKeyEvent>
#include <QJSValue>
#include <QQmlApplicationEngine>
#include <QSGRendererInterface>
#include "app/StartupTrace.h"
#include "app/InstanceServer.h"
#include <QFontDatabase>
#include <memory>
#include <span>
#include <thread>
#include <QQmlError>
#include <QQuickItem>
#include <QQuickStyle>
#include <QQuickWindow>
#include <QSignalBlocker>
#include <QStyleHints>
#include <QTimer>
#include <algorithm>

namespace {
void addLaunchOptions(QCommandLineParser& parser) {
    parser.addOption({QStringLiteral("anonymous"), QStringLiteral("Start anonymously, overriding Settings")});
    parser.addOption({QStringLiteral("contact"), QStringLiteral("Start with an available contact, overriding Settings")});
    parser.addOption({QStringLiteral("new-agent"), QStringLiteral("Start an agent; prompt for backend if omitted")});
    parser.addOption({QStringLiteral("no-new-agent"), QStringLiteral("Open the desktop without starting an agent, overriding Settings")});
    parser.addOption({QStringLiteral("backend"), QStringLiteral("Start with claude, codex, grok, agy, opencode, or deepseek (implies --new-agent)"), QStringLiteral("backend")});
    parser.addOption({QStringLiteral("cwd"), QStringLiteral("Workspace directory; skip directory selection"), QStringLiteral("directory")});
    parser.addOption({QStringLiteral("model"), QStringLiteral("Use this backend model ID"), QStringLiteral("model")});
    parser.addOption({QStringLiteral("effort"), QStringLiteral("Use this model reasoning effort"), QStringLiteral("effort")});
    parser.addOption({QStringLiteral("preview-versions"), QStringLiteral("Manage saved preview versions")});
}
} // namespace

int main(int argc, char* argv[]) {
    clarp::StartupTrace::mark("main");
    // A later launch of the same Clarp opens a window in the running process
    // (~57 ms) instead of starting another (~210 ms); see InstanceServer.h.
    QStringList launchArguments;
    for (const char* argument : std::span(argv, static_cast<size_t>(argc)).subspan(1))
        launchArguments.append(QString::fromLocal8Bit(argument));
    const QString instanceSocket = clarp::instanceSocketPath(launchArguments);
    if (clarp::forwardToRunningInstance(instanceSocket, launchArguments)) {
        clarp::StartupTrace::mark("forwarded-to-running-instance");
        return EXIT_SUCCESS;
    }
    // The application owns its Qt Quick style. Host-only QWidget themes such
    // as Kvantum are often absent from Flatpak/AppImage runtimes and should not
    // make a portable launch noisy or fail plugin discovery.
    qunsetenv("QT_STYLE_OVERRIDE");
    QApplication::setApplicationName(QStringLiteral("Clarp"));
    // Screenshot runs must never read or mutate the user's persisted pane
    // tree, drafts, or view preferences. QSettings keys its storage by the
    // application name, so use an isolated namespace before AppController is
    // constructed.
    if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_PATH")) {
        QApplication::setApplicationName(QStringLiteral("ClarpScreenshot"));
    }
    QApplication::setApplicationDisplayName(QStringLiteral("Clarp"));
    QApplication::setOrganizationName(QStringLiteral("MaxTeaBag"));
    QApplication::setOrganizationDomain(QStringLiteral("maxteabag.com"));
    QApplication::setApplicationVersion(QStringLiteral(CLARP_DESKTOP_VERSION));
    QQuickStyle::setStyle(QStringLiteral("Basic"));
    // Qt Quick's software renderer paints the first frame ~60 ms sooner (no
    // EGL/GL context setup) and keeps each instance ~60 MB smaller (no GPU
    // driver mappings). Several instances run side by side, so that matters
    // more than GPU compositing for a mostly static text UI. CLARP_RENDERER=gl
    // or an explicit QT_QUICK_BACKEND restores the GPU path.
    if (!qEnvironmentVariableIsSet("QT_QUICK_BACKEND")
        && qEnvironmentVariable("CLARP_RENDERER") != QStringLiteral("gl")) {
        QQuickWindow::setGraphicsApi(QSGRendererInterface::Software);
    }

    QApplication application(argc, argv);
    clarp::StartupTrace::mark("application");
    QCommandLineParser launchParser;
    launchParser.setApplicationDescription(QStringLiteral("Clarp desktop and agent launcher"));
    launchParser.addHelpOption();
    launchParser.addVersionOption();
    addLaunchOptions(launchParser);
    launchParser.process(application);
    // The first Text item paid ~50 ms on the GUI thread for fontconfig to
    // enumerate the system fonts. The font database is shared and thread-safe,
    // so populate it in parallel with QML engine setup instead. Started after
    // --help/--version exit, and joined before the application is destroyed.
    struct JoinOnExit {
        std::thread thread;
        explicit JoinOnExit(std::thread started) : thread(std::move(started)) {}
        JoinOnExit(const JoinOnExit&) = delete;
        JoinOnExit& operator=(const JoinOnExit&) = delete;
        JoinOnExit(JoinOnExit&&) = delete;
        JoinOnExit& operator=(JoinOnExit&&) = delete;
        ~JoinOnExit() { if (thread.joinable()) thread.join(); }
    } fontWarmup(std::thread([] {
        const QStringList families = QFontDatabase::families();
        for (const QString& family : {QStringLiteral("JetBrains Mono"), QStringLiteral("Literata")})
            if (families.contains(family)) (void)QFontDatabase::styles(family);
        clarp::StartupTrace::mark("fonts-warm");
    }));
    const QString launchBackend = launchParser.value(QStringLiteral("backend")).trimmed().toLower();
    const int anonymousMode = launchParser.isSet(QStringLiteral("anonymous")) ? 1 : launchParser.isSet(QStringLiteral("contact")) ? 0 : -1;
    const bool explicitAgentLaunch = launchParser.isSet(QStringLiteral("cwd")) || anonymousMode >= 0 || launchParser.isSet(QStringLiteral("new-agent"))
        || launchParser.isSet(QStringLiteral("backend")) || launchParser.isSet(QStringLiteral("model"))
        || launchParser.isSet(QStringLiteral("effort"));
    if ((launchParser.isSet(QStringLiteral("anonymous")) && launchParser.isSet(QStringLiteral("contact")))
        || (explicitAgentLaunch && launchParser.isSet(QStringLiteral("no-new-agent")))
        || (launchParser.isSet(QStringLiteral("backend")) && !QStringList{
            QStringLiteral("claude"), QStringLiteral("codex"), QStringLiteral("grok"),
            QStringLiteral("agy"), QStringLiteral("opencode"), QStringLiteral("deepseek")}.contains(launchBackend))) {
        qCritical("Invalid backend or conflicting agent launch flags. See --help.");
        return EXIT_FAILURE;
    }
    QFont uiFont = application.font();
    uiFont.setFamily(QStringLiteral("JetBrains Mono"));
    uiFont.setStyleHint(QFont::Monospace);
    QApplication::setFont(uiFont);
    application.styleHints()->setColorScheme(Qt::ColorScheme::Dark);
    const QPalette platformPalette = application.palette();
    QApplication::setPalette(clarp::desktopPalette(platformPalette));
    application.setWindowIcon(QIcon(QStringLiteral(":/qt/qml/Clarp/Desktop/resources/clarp.svg")));

    // Each launch owns its window and event loop; no process-wide activation lock.
    QQmlApplicationEngine engine;
    QObject::connect(&engine, &QQmlApplicationEngine::warnings, &application,
                     [](const auto& warnings) {
                         for (const QQmlError& warning : warnings) {
                             qCritical().noquote() << warning.toString();
                         }
                     });
    QObject::connect(
        &engine, &QQmlApplicationEngine::objectCreationFailed, &application,
        [] { QCoreApplication::exit(EXIT_FAILURE); }, Qt::QueuedConnection);
    const bool versionManager = application.arguments().contains(QStringLiteral("--preview-versions"));
    const bool restoreDesktop = qEnvironmentVariable("CLARP_RESTORE_DESKTOP") == QStringLiteral("1");
    const QString restoreSession = qEnvironmentVariable("CLARP_RESTORE_SESSION");
    qunsetenv("CLARP_RESTORE_DESKTOP");
    qunsetenv("CLARP_RESTORE_SESSION");
    const bool launchOnStartup = !restoreDesktop && !versionManager && !launchParser.isSet(QStringLiteral("no-new-agent"))
        && (explicitAgentLaunch || (QSettings().value(QStringLiteral("launch/newAgentOnStartup"), true).toBool()
            && !qEnvironmentVariableIsSet("CLARP_SCREENSHOT_PATH")));
    const bool emptyStartup = !restoreDesktop && !versionManager && launchParser.isSet(QStringLiteral("no-new-agent"));
    application.setProperty("clarpEmptyStartup", emptyStartup);
    // Launch mode pauses fleet loading so an auto-started agent is not slowed
    // by it. Only a command-line launch that names a backend auto-starts; the
    // interactive New Session hub needs the fleet (its contacts come from the
    // snapshot) and sits over a live sidebar, which stayed "No agents yet"
    // until an agent was created when this covered every launch.
    const bool autoStartLaunch = launchOnStartup && !launchBackend.isEmpty();
    application.setProperty("clarpLaunchMode", autoStartLaunch);
    if (!versionManager) engine.setInitialProperties({{QStringLiteral("launchOnStartup"), launchOnStartup},
        {QStringLiteral("sidebarVisible"), emptyStartup}});
    if (versionManager) application.setApplicationName(QStringLiteral("ClarpPreviewVersionManager"));
    clarp::StartupTrace::mark("qml-load-start");
    engine.loadFromModule("Clarp.Desktop", versionManager ? "PreviewVersionWindow" : "Main");
    clarp::StartupTrace::mark("qml-loaded");

    std::unique_ptr<clarp::StallMonitor> stallMonitor;
    std::unique_ptr<clarp::DesktopIntegration> desktopIntegration;
    std::unique_ptr<clarp::DesktopPresence> desktopPresence;
    QQuickWindow* rootWindow = nullptr;
    clarp::AppController* controller = nullptr;
    if (!engine.rootObjects().isEmpty()) {
        rootWindow = qobject_cast<QQuickWindow*>(engine.rootObjects().constFirst());
        controller = engine.rootObjects().constFirst()->findChild<clarp::AppController*>();
        if (clarp::StartupTrace::enabled() && rootWindow != nullptr) {
            auto* traceContext = new QObject(&application);
            QObject::connect(rootWindow, &QQuickWindow::frameSwapped, traceContext,
                [rootWindow, controller, traceContext, first = true]() mutable {
                    if (first) { first = false; clarp::StartupTrace::mark("first-frame"); }
                    if (controller == nullptr || controller->agents()->rowCount() > 0) {
                        clarp::StartupTrace::mark("first-frame-with-agents");
                        traceContext->deleteLater();
                        // Benchmarks and the QML profiler need a clean exit.
                        if (qEnvironmentVariableIsSet("CLARP_STARTUP_TRACE_EXIT_MS"))
                            QTimer::singleShot(qEnvironmentVariableIntValue("CLARP_STARTUP_TRACE_EXIT_MS"),
                                               QCoreApplication::instance(), &QCoreApplication::quit);
                    }
                    Q_UNUSED(rootWindow)
                });
            if (controller != nullptr)
                QObject::connect(controller->agents(), &clarp::AgentListModel::countChanged, traceContext,
                    [controller, done = false]() mutable {
                        if (!done && controller->agents()->rowCount() > 0) {
                            done = true;
                            clarp::StartupTrace::mark("agents-applied");
                        }
                    });
        }
        if (rootWindow != nullptr && controller != nullptr) {
            // Qt Basic reads control colours from the application palette, so
            // the saved reading theme and every later change restyle it too.
            const auto applyThemePalette = [controller, platformPalette] {
                QApplication::setPalette(clarp::desktopPalette(
                    platformPalette, clarp::readingTheme(controller->readingTheme())));
            };
            applyThemePalette();
            QObject::connect(controller, &clarp::AppController::readingThemeChanged, controller, applyThemePalette);
            if (restoreDesktop) controller->restoreDesktopSession(restoreSession);
            // The watchdog, memory log, tray/MPRIS and login presence are not
            // needed for the first frame, so they start right after it. A window
            // that is not on screen yet may not render at all, so they also
            // start after a second without a frame; whichever comes first wins.
            auto* deferredServicesOwner = new QObject(&application);
            auto deferredServicesStarted = std::make_shared<bool>(false);
            const auto startDeferredServices = [&, rootWindow, controller, deferredServicesOwner, deferredServicesStarted] {
                if (*deferredServicesStarted) return;
                *deferredServicesStarted = true;
                clarp::StartupTrace::mark("desktop-services-start");
                // Once a minute, log what the process holds so an out-of-memory kill
                // leaves a trend in the journal: kernel RSS split, live Qt Quick
                // items, and the controller's caches. CLARP_MEMORY_LOG_SECONDS=0 disables.
                const int memoryLogSeconds = qEnvironmentVariableIsSet("CLARP_MEMORY_LOG_SECONDS")
                    ? qEnvironmentVariableIntValue("CLARP_MEMORY_LOG_SECONDS") : 60;
                // GUI stall watchdog: any block longer than the threshold writes the
                // GUI thread's stack to the stall log. CLARP_STALL_THRESHOLD_MS=0
                // disables it.
                // Screenshot and test runs (CLARP_SCREENSHOT_PATH) keep it off unless
                // asked: they must not signal the GUI thread mid-test or write into
                // the user's stall log.
                const bool screenshotRun = qEnvironmentVariableIsSet("CLARP_SCREENSHOT_PATH");
                const int stallThresholdMs = qEnvironmentVariableIsSet("CLARP_STALL_THRESHOLD_MS")
                    ? qEnvironmentVariableIntValue("CLARP_STALL_THRESHOLD_MS") : (screenshotRun ? 0 : 150);
                const int stallMemoryMb = qEnvironmentVariableIsSet("CLARP_STALL_MEMORY_MB")
                    ? qEnvironmentVariableIntValue("CLARP_STALL_MEMORY_MB") : (screenshotRun ? 0 : 1536);
                stallMonitor = std::make_unique<clarp::StallMonitor>(
                    stallThresholdMs, qEnvironmentVariable("CLARP_STALL_LOG"), nullptr, stallMemoryMb);
                clarp::StallMonitor* stalls = stallMonitor.get();
                if (memoryLogSeconds > 0) {
                    auto* memoryLog = new QTimer(controller);
                    memoryLog->setInterval(memoryLogSeconds * 1000);
                    QObject::connect(memoryLog, &QTimer::timeout, controller, [rootWindow, controller, stalls] {
                        QVariantMap report = clarp::processMemoryKb();
                        report.insert(clarp::windowItemCounts(rootWindow));
                        report.insert(controller->memoryCounters());
                        report.insert(QStringLiteral("cpuMsPerSec"), clarp::processCpuMsPerSecond());
                        report.insert(QStringLiteral("stalls"), stalls->stallCount());
                        report.insert(QStringLiteral("longestStallMs"), stalls->takeLongestStallMs());
                        qInfo().noquote() << "memory"
                            << QString::fromUtf8(QJsonDocument(QJsonObject::fromVariantMap(report)).toJson(QJsonDocument::Compact));
                    });
                    memoryLog->start();
                }
                desktopIntegration =
                    std::make_unique<clarp::DesktopIntegration>(rootWindow, controller, &application);
                if (!qEnvironmentVariableIsSet("CLARP_SCREENSHOT_PATH")) {
                    desktopPresence = std::make_unique<clarp::DesktopPresence>(rootWindow, &application);
                    auto* presence = desktopPresence.get();
                    QObject::connect(presence, &clarp::DesktopPresence::presenceReport, controller, &clarp::AppController::reportDesktopPresence);
                    QObject::connect(presence, &clarp::DesktopPresence::applicationActivity, controller, &clarp::AppController::reportApplicationActivity);
                    QObject::connect(controller, &clarp::AppController::pauseMobilePushChanged, presence,
                        [presence, controller] { presence->setEnabled(controller->pauseMobilePush()); });
                    QObject::connect(controller, &clarp::AppController::connectedChanged, presence,
                        [presence, controller] { presence->setConnected(controller->connected()); });
                    presence->setEnabled(controller->pauseMobilePush());
                    presence->setConnected(controller->connected());
                }
                clarp::StartupTrace::mark("desktop-services-ready");
                deferredServicesOwner->deleteLater();
            };
            QObject::connect(rootWindow, &QQuickWindow::frameSwapped, deferredServicesOwner,
                [deferredServicesOwner, startDeferredServices] {
                    QTimer::singleShot(0, deferredServicesOwner, startDeferredServices);
                }, Qt::SingleShotConnection);
            QTimer::singleShot(1000, deferredServicesOwner, startDeferredServices);
        }
    }
    if (rootWindow != nullptr && controller != nullptr && launchOnStartup) {
        if (autoStartLaunch) controller->setLaunchMode(true);
        const QString launchDirectory = launchParser.value(QStringLiteral("cwd"));
        const QString launchModel = launchParser.value(QStringLiteral("model"));
        const QString launchEffort = launchParser.value(QStringLiteral("effort"));
        QTimer::singleShot(0, rootWindow, [rootWindow, launchBackend, launchModel, launchEffort, anonymousMode, launchDirectory] {
            QMetaObject::invokeMethod(rootWindow, "openLaunchAgent",
                Q_ARG(QVariant, launchBackend), Q_ARG(QVariant, launchModel), Q_ARG(QVariant, launchEffort), Q_ARG(QVariant, anonymousMode), Q_ARG(QVariant, launchDirectory));
        });
    }
    clarp::InstanceServer instanceServer;
    if (rootWindow != nullptr && controller != nullptr && !versionManager && instanceServer.listen(instanceSocket)) {
        QObject::connect(&instanceServer, &clarp::InstanceServer::windowRequested, &application,
            [&engine, controller](const QStringList& arguments) {
                QCommandLineParser parser;
                addLaunchOptions(parser);
                if (!parser.parse(QStringList{QCoreApplication::applicationFilePath()} + arguments)) return;
                const QString backend = parser.value(QStringLiteral("backend")).trimmed().toLower();
                const int anonymous = parser.isSet(QStringLiteral("anonymous")) ? 1
                    : parser.isSet(QStringLiteral("contact")) ? 0 : -1;
                const bool explicitLaunch = parser.isSet(QStringLiteral("cwd")) || anonymous >= 0
                    || parser.isSet(QStringLiteral("new-agent")) || parser.isSet(QStringLiteral("backend"))
                    || parser.isSet(QStringLiteral("model")) || parser.isSet(QStringLiteral("effort"));
                const bool noNewAgent = parser.isSet(QStringLiteral("no-new-agent"));
                const bool launch = !noNewAgent && (explicitLaunch
                    || QSettings().value(QStringLiteral("launch/newAgentOnStartup"), true).toBool());
                clarp::StartupTrace::mark("window-requested");
                engine.setInitialProperties({{QStringLiteral("launchOnStartup"), launch},
                                             {QStringLiteral("sidebarVisible"), noNewAgent}});
                engine.loadFromModule("Clarp.Desktop", "Main");
                auto* window = qobject_cast<QQuickWindow*>(engine.rootObjects().constLast());
                if (window == nullptr) return;
                controller->watchMotionWindow(window);
                clarp::StartupTrace::mark("window-loaded");
                if (clarp::StartupTrace::enabled())
                    QObject::connect(window, &QQuickWindow::frameSwapped, window,
                        [window, first = true]() mutable {
                            if (first) { first = false; clarp::StartupTrace::mark("window-first-frame"); }
                            Q_UNUSED(window)
                        });
                // A closed extra window is destroyed with its controller, so it
                // stops costing memory; the first window keeps the process state.
                QObject::connect(window, &QWindow::visibleChanged, window, [window](bool visible) {
                    if (!visible) window->deleteLater();
                });
                if (launch) {
                    const QString directory = parser.value(QStringLiteral("cwd"));
                    const QString model = parser.value(QStringLiteral("model"));
                    const QString effort = parser.value(QStringLiteral("effort"));
                    QTimer::singleShot(0, window, [window, backend, model, effort, anonymous, directory] {
                        QMetaObject::invokeMethod(window, "openLaunchAgent", Q_ARG(QVariant, backend),
                            Q_ARG(QVariant, model), Q_ARG(QVariant, effort), Q_ARG(QVariant, anonymous),
                            Q_ARG(QVariant, directory));
                    });
                }
                window->requestActivate();
            });
    }
    const QString screenshotPath = qEnvironmentVariable("CLARP_SCREENSHOT_PATH");
    if (!screenshotPath.isEmpty() && rootWindow != nullptr && controller != nullptr) startDesktopResearch(application, rootWindow, controller);
    if (!screenshotPath.isEmpty() && controller != nullptr && qEnvironmentVariableIsSet("CLARP_SCREENSHOT_MINIMAL_UI"))
        controller->setMinimalUi(qEnvironmentVariableIntValue("CLARP_SCREENSHOT_MINIMAL_UI") != 0);
    if (!screenshotPath.isEmpty() && controller != nullptr && qEnvironmentVariableIsSet("CLARP_SCREENSHOT_READING_THEME"))
        controller->setReadingTheme(qEnvironmentVariable("CLARP_SCREENSHOT_READING_THEME"));
    const QString screenshotLayout = qEnvironmentVariable("CLARP_SCREENSHOT_LAYOUT");
    const QString screenshotView = qEnvironmentVariable("CLARP_SCREENSHOT_VIEW");
    const QString screenshotScenario = qEnvironmentVariable("CLARP_SCREENSHOT_SCENARIO");
    const QString screenshotPopup = qEnvironmentVariable("CLARP_SCREENSHOT_OPEN_POPUP");
    if (!screenshotPath.isEmpty() && controller != nullptr && !screenshotLayout.isEmpty()) {
        QTimer::singleShot(1'000, &application, [controller, screenshotLayout] {
            controller->panes()->splitActive(QStringLiteral("vertical"),
                                             controller->selectedSession());
            if (screenshotLayout == QStringLiteral("nested")) {
                controller->panes()->splitActive(QStringLiteral("horizontal"),
                                                 controller->selectedSession());
            } else if (screenshotLayout == QStringLiteral("zoomed")) {
                const QString paneId = controller->panes()->activePaneId();
                controller->setPaneDraft(
                    paneId, controller->selectedSession(),
                    QStringLiteral("Draft preserved while this pane is zoomed"));
                controller->requestComposerFocus(paneId);
                controller->panes()->toggleZoom();
            } else if (screenshotLayout == QStringLiteral("grid4")) {
                controller->panes()->splitActive(QStringLiteral("horizontal"),
                                                 controller->selectedSession());
                controller->panes()->navigate(QStringLiteral("left"));
                controller->panes()->splitActive(QStringLiteral("horizontal"),
                                                 controller->selectedSession());
                const QVariantList fourPanes = controller->panes()->paneLayout();
                for (const QVariant& value : fourPanes) {
                    controller->panes()->focusPane(
                        value.toMap().value(QStringLiteral("id")).toString());
                    controller->panes()->splitActive(QStringLiteral("vertical"),
                                                     controller->selectedSession());
                }
                const QVariantList eightPanes = controller->panes()->paneLayout();
                for (const QVariant& value : eightPanes) {
                    controller->panes()->focusPane(
                        value.toMap().value(QStringLiteral("id")).toString());
                    controller->panes()->splitActive(QStringLiteral("horizontal"),
                                                     controller->selectedSession());
                }
            }
        });
    }
    if (!screenshotPath.isEmpty() && rootWindow != nullptr && !screenshotPopup.isEmpty()) {
        QTimer::singleShot(1'500, &application, [rootWindow, screenshotPopup] {
            auto* control = rootWindow->findChild<QObject*>(screenshotPopup);
            auto* popup = control != nullptr ? control->property("popup").value<QObject*>() : nullptr;
            if (popup == nullptr || !QMetaObject::invokeMethod(popup, "open")) {
                qCritical("Requested screenshot popup could not be opened");
                QCoreApplication::exit(EXIT_FAILURE);
                return;
            }
            auto* palette = control->property("palette").value<QObject*>();
            auto* background = popup->property("background").value<QObject*>();
            if (palette == nullptr || background == nullptr ||
                palette->property("midlight").value<QColor>() != QColor(QStringLiteral("#41445a")) ||
                background->property("color").value<QColor>().lightnessF() >= 0.25) {
                qCritical("Light system colors leaked into the control or popup palette");
                QCoreApplication::exit(EXIT_FAILURE);
            }
        });
    }
    // A report fixture whose HTML deliberately contains every remote-fetch
    // vector Qt's rich text engine honours. CLARP_REPORT_TRACKER_ORIGIN lets a
    // CTest point those references at a listener and assert nothing is fetched.
    if (!screenshotPath.isEmpty() && controller != nullptr && rootWindow != nullptr
        && screenshotScenario == QStringLiteral("report")) {
        QTimer::singleShot(1'950, &application, [controller, rootWindow] {
            const QString tracker = qEnvironmentVariable("CLARP_REPORT_TRACKER_ORIGIN",
                                                         QStringLiteral("http://tracker.invalid"));
            const QString body = QStringLiteral(
                "<html><head><style>@import url(\"%1/imported.css\");"
                "body{background-image:url('%1/bg.png')}"
                ".card{background:url(%1/shorthand.png)}</style></head><body>"
                "<h1>Deployment review</h1>"
                "<p style=\"background-image:url(%1/inline.png)\">Three services were "
                "redeployed. Latency returned to baseline within four minutes.</p>"
                "<h2>Measured results</h2>"
                "<table border=\"1\" background=\"%1/tablebg.png\">"
                "<thead><tr><th>Service</th><th>p95 before</th><th>p95 after</th></tr></thead>"
                "<tbody><tr><td>api</td><td>1.8 s</td><td>240 ms</td></tr>"
                "<tr><td>worker</td><td>920 ms</td><td>310 ms</td></tr></tbody></table>"
                "<h2>Follow-ups</h2><ul><li>Re-run the load test"
                "<ul><li>include the cold-start path</li></ul></li>"
                "<li>Delete the temporary index</li></ul>"
                "<blockquote>The N+1 query was the whole regression.</blockquote>"
                "<p>Full detail: <a href=\"https://example.com/deploy/report\">the run log</a>"
                " and <img src=\"%1/pixel.png\" width=\"12\" height=\"12\"> a tracking pixel.</p>"
                "<script>fetch('%1/beacon')</script>"
                "</body></html>").arg(tracker);
            controller->seedScreenshotArtifacts({QVariantMap{
                {QStringLiteral("artifact_id"), QStringLiteral("report-fixture")},
                {QStringLiteral("type"), QStringLiteral("document")},
                {QStringLiteral("title"), QStringLiteral("Deployment review")},
                {QStringLiteral("summary"), QStringLiteral("What changed and what it measured")},
                {QStringLiteral("session"), controller->selectedSession()},
                {QStringLiteral("content"), body}}});
            if (QObject* view = rootWindow->findChild<QObject*>(QStringLiteral("reportView"))) {
                QMetaObject::invokeMethod(view, "open",
                                          Q_ARG(QVariant, QStringLiteral("report-fixture")));
            } else {
                qCritical("The report view is missing");
                QCoreApplication::exit(EXIT_FAILURE);
                return;
            }
            // A wrong reader parses the HTML into an empty document that still
            // reports a valid width, so assert real rendered height and the
            // absence of any reference that would leave this machine.
            QTimer::singleShot(900, qApp, [rootWindow] {
                auto* rendered = rootWindow->findChild<QQuickItem*>(QStringLiteral("reportBody"));
                if (rendered == nullptr || rendered->height() < 120) {
                    qCritical("The report body did not render (height %f)",
                              rendered == nullptr ? -1.0 : rendered->height());
                    QCoreApplication::exit(EXIT_FAILURE);
                }
            });
        });
    }
    if (!screenshotPath.isEmpty() && rootWindow != nullptr && !screenshotView.isEmpty()) {
        QTimer::singleShot(1'000, &application, [rootWindow, controller, screenshotView] {
            if (screenshotView == QStringLiteral("idleContacts")) {
                if (QObject* picker = rootWindow->findChild<QObject*>(QStringLiteral("quickSwitcher"))) {
                    QMetaObject::invokeMethod(picker, "openContacts", Q_ARG(QVariant, false));
                }
                return;
            }
            if (screenshotView == QStringLiteral("pairConversations")) {
                if (QObject* list = rootWindow->findChild<QObject*>(QStringLiteral("chatList"))) {
                    list->setProperty("showingPairs", true);
                }
                return;
            }
            if (QObject* view = rootWindow->findChild<QObject*>(screenshotView)) {
                if (screenshotView == QStringLiteral("settingsPanel"))
                    rootWindow->setProperty("selectedSurface", QStringLiteral("settings"));
                else if (screenshotView == QStringLiteral("teamsPanel"))
                    rootWindow->setProperty("selectedSurface", QStringLiteral("teams"));
                else if (screenshotView == QStringLiteral("updatesPanel"))
                    rootWindow->setProperty("selectedSurface", QStringLiteral("updates"));
                // The rename dialog is normally opened with the chat it targets,
                // so a bare visible=true would capture an empty form.
                if (controller != nullptr && screenshotView == QStringLiteral("renameAgent")) {
                    const QString session = controller->selectedSession();
                    view->setProperty("session", session);
                    view->setProperty("currentName", controller->agentName(session));
                }
                if (controller != nullptr &&
                    (screenshotView == QStringLiteral("agentProfilePanel") ||
                     screenshotView == QStringLiteral("queueDialog"))) {
                    const QString session = controller->selectedSession();
                    view->setProperty("session", session);
                    if (screenshotView == QStringLiteral("agentProfilePanel")) {
                        controller->loadAgentProfile(session);
                    } else {
                        controller->loadTurnQueue(session);
                    }
                }
                if (screenshotView == QStringLiteral("quickSwitcher"))
                    view->setProperty("query", qEnvironmentVariable("CLARP_SCREENSHOT_QUERY"));
                // The hub seeds its provider, directory and selection in open().
                if (screenshotView == QStringLiteral("newSessionHub")) {
                    QMetaObject::invokeMethod(view, "open", Q_ARG(QVariant, false), Q_ARG(QVariant, false));
                    return;
                }
                view->setProperty("visible", true);
            }
        });
    }
    // Screenshot-only: open a specific chat, including an agent-conversation
    // projection that no fixture scenario can select on its own.
    if (!screenshotPath.isEmpty() && controller != nullptr
        && qEnvironmentVariableIsSet("CLARP_SCREENSHOT_SELECT_SESSION")) {
        const QString requested = qEnvironmentVariable("CLARP_SCREENSHOT_SELECT_SESSION");
        QTimer::singleShot(1'400, &application, [controller, requested] {
            if (!requested.isEmpty()) {
                controller->selectSession(requested);
            }
        });
    }
    if (!screenshotPath.isEmpty() && rootWindow != nullptr) {
        const QStringList size = qEnvironmentVariable("CLARP_SCREENSHOT_SIZE").split(u'x');
        if (size.size() == 2) {
            rootWindow->resize(std::max(760, size.at(0).toInt()),
                               std::max(520, size.at(1).toInt()));
        }
    }
    // Background jobs, sub-agents and nested helpers: three agents running
    // 0, 1 and 3 processes, a running helper under its parent, two finished
    // helpers collapsed, and a transcript with Harness sub-agent cells.
    // CLARP_SCREENSHOT_OPEN_PROCESSES=header|sidebar opens the process list.
    if (!screenshotPath.isEmpty() && controller != nullptr && rootWindow != nullptr
        && screenshotScenario == QStringLiteral("background-processes")) {
        QTimer::singleShot(1'700, &application, [controller, rootWindow] {
            const qint64 now = QDateTime::currentMSecsSinceEpoch();
            const auto row = [now](const QString& session, const QString& persona, qint64 ageMs,
                                   const QJsonObject& extra) {
                QJsonObject agent{{QStringLiteral("agent_id"), session + QStringLiteral("-id")},
                                  {QStringLiteral("session"), session},
                                  {QStringLiteral("persona"), persona},
                                  {QStringLiteral("backend"), QStringLiteral("claude")},
                                  {QStringLiteral("cwd"), QStringLiteral("/home/user/src/clarp")},
                                  {QStringLiteral("alive"), true},
                                  {QStringLiteral("latest_state"), QStringLiteral("idle")},
                                  {QStringLiteral("last_activity"), static_cast<double>(now - ageMs)}};
                for (auto it = extra.begin(); it != extra.end(); ++it) agent.insert(it.key(), it.value());
                return agent;
            };
            const auto jobs = [](int count, int subAgents) {
                return QJsonObject{{QStringLiteral("count"), count}, {QStringLiteral("sub_agents"), subAgents}};
            };
            const auto helper = [](const QString& state) {
                return QJsonObject{{QStringLiteral("role"), QStringLiteral("helper")},
                                   {QStringLiteral("parent_agent_id"), QStringLiteral("atlas-id")},
                                   {QStringLiteral("helper_state"), state}};
            };
            QJsonObject scout = helper(QStringLiteral("running"));
            scout.insert(QStringLiteral("latest_state"), QStringLiteral("tool"));
            scout.insert(QStringLiteral("status_text"), QStringLiteral("Reading ProtocolTypes.cpp"));
            scout.insert(QStringLiteral("last_message"), QStringLiteral("Mapping the snapshot fields"));
            QJsonObject atlas{{QStringLiteral("background_jobs"), jobs(2, 1)},
                              {QStringLiteral("latest_state"), QStringLiteral("background")},
                              {QStringLiteral("status_text"), QStringLiteral("2 background jobs running")},
                              {QStringLiteral("last_message"), QStringLiteral("Sent Scout to map the protocol")},
                              {QStringLiteral("role"), QStringLiteral("agent")},
                              {QStringLiteral("child_count"), 3},
                              {QStringLiteral("running_children"), 1}};
            QJsonObject beacon{{QStringLiteral("background_jobs"), jobs(1, 0)},
                               {QStringLiteral("latest_state"), QStringLiteral("background")},
                               {QStringLiteral("status_text"), QStringLiteral("Watching the release pipeline")},
                               {QStringLiteral("last_message"), QStringLiteral("I'll tell you when CI finishes")}};
            QJsonObject done1 = helper(QStringLiteral("done"));
            done1.insert(QStringLiteral("last_message"), QStringLiteral("Report delivered"));
            QJsonObject done2 = helper(QStringLiteral("reported"));
            controller->agents()->applySnapshot({{QStringLiteral("agents"), QJsonArray{
                row(QStringLiteral("scout"), QStringLiteral("Scout"), 20'000, scout),
                row(QStringLiteral("atlas"), QStringLiteral("Atlas"), 60'000, atlas),
                row(QStringLiteral("quill"), QStringLiteral("Quill"), 30'000, done1),
                row(QStringLiteral("ember"), QStringLiteral("Ember"), 90'000, done2),
                row(QStringLiteral("beacon"), QStringLiteral("Beacon"), 300'000, beacon),
                row(QStringLiteral("nova"), QStringLiteral("Nova"), 900'000,
                    {{QStringLiteral("last_message"), QStringLiteral("All tests pass on main")}}),
            }}});
            const auto job = [now](const QString& id, const QString& agent, const QString& kind,
                                   const QString& title, const QString& detail, qint64 startedAgo,
                                   qint64 heartbeatAgo) {
                return QJsonObject{{QStringLiteral("job_id"), id},
                                   {QStringLiteral("agent_id"), agent},
                                   {QStringLiteral("session"), agent.chopped(3)},
                                   {QStringLiteral("kind"), kind},
                                   {QStringLiteral("title"), title},
                                   {QStringLiteral("detail"), detail},
                                   {QStringLiteral("status"), QStringLiteral("running")},
                                   {QStringLiteral("started_at"), static_cast<double>(now - startedAgo)},
                                   {QStringLiteral("updated_at"), static_cast<double>(now - heartbeatAgo)},
                                   {QStringLiteral("heartbeat_at"), static_cast<double>(now - heartbeatAgo)}};
            };
            controller->seedScreenshotBackgroundJobs({{QStringLiteral("jobs"), QJsonArray{
                job(QStringLiteral("deploy"), QStringLiteral("atlas-id"), QStringLiteral("watch"),
                    QStringLiteral("Watch the preview deploy"), QStringLiteral("clarp-desktop-preview"),
                    1'140'000, 6'000),
                job(QStringLiteral("audit"), QStringLiteral("atlas-id"), QStringLiteral("sub-agent"),
                    QStringLiteral("Audit the SSE parser"), QStringLiteral("claude · sonnet"), 260'000, 12'000),
                job(QStringLiteral("ci"), QStringLiteral("beacon-id"), QStringLiteral("watch"),
                    QStringLiteral("Watching the release pipeline"), QStringLiteral("GitHub Actions"),
                    420'000, 3'000),
            }}});
            QString session = qEnvironmentVariable("CLARP_SCREENSHOT_SELECT_SESSION");
            if (session.isEmpty()) session = QStringLiteral("atlas");
            {
                const QSignalBlocker blockPaneSelection(controller->panes());
                controller->panes()->setActiveSession(session);
            }
            emit controller->panes()->treeChanged();
            controller->selectSession(session);
            if (clarp::ConversationModel* model = controller->conversationForSession(session)) {
                const auto cell = [](const QString& id, const QString& title, const QString& summary,
                                     const QString& status, const QString& label, const QString& text) {
                    return QJsonObject{{QStringLiteral("id"), id},
                                       {QStringLiteral("kind"), QStringLiteral("subagents")},
                                       {QStringLiteral("title"), title},
                                       {QStringLiteral("summary"), summary},
                                       {QStringLiteral("status"), status},
                                       {QStringLiteral("lines"), QJsonArray{QJsonObject{
                                           {QStringLiteral("label"), label},
                                           {QStringLiteral("text"), text}}}}};
                };
                model->applyLog({{QStringLiteral("conversation_id"), QStringLiteral("screenshot-processes")},
                                 {QStringLiteral("latest_revision"), 2},
                                 {QStringLiteral("turns"), QJsonArray{
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-user")},
                                {QStringLiteral("role"), QStringLiteral("user")},
                                {QStringLiteral("text"), QStringLiteral("Map the protocol and audit the parser in parallel.")},
                                {QStringLiteral("revision"), 1}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-agents")},
                                {QStringLiteral("role"), QStringLiteral("assistant")},
                                {QStringLiteral("text"), QStringLiteral("Two sub-agents are on it; I'll merge their findings.")},
                                {QStringLiteral("revision"), 2},
                                {QStringLiteral("activity_count"), 3},
                                {QStringLiteral("display_cells"), QJsonArray{
                                    cell(QStringLiteral("c1"), QStringLiteral("Spawned agent"), QStringLiteral("Kepler (explorer)"),
                                         QStringLiteral("ok"), QStringLiteral("Task"), QStringLiteral("Map every snapshot field the desktop reads")),
                                    cell(QStringLiteral("c2"), QStringLiteral("Waiting for agents"), QStringLiteral("2 agents"),
                                         QStringLiteral("running"), QStringLiteral("Kepler"), QStringLiteral("Running - reading AgentListModel.cpp")),
                                    cell(QStringLiteral("c3"), QStringLiteral("Finished waiting"), QStringLiteral("Hubble (reviewer)"),
                                         QStringLiteral("ok"), QStringLiteral("Hubble"), QStringLiteral("Completed - no parser regressions")),
                                }}}}}},
                                clarp::ConversationModel::LoadKind::Tail);
            }
            controller->setToolsVisible(true);
            controller->clearError();
            // The fixture Host is offline on purpose; its connection errors
            // would cover the header this scenario exists to show.
            QTimer::singleShot(500, controller, [controller, session] {
                controller->clearError();
                if (clarp::ConversationModel* model = controller->conversationForSession(session))
                    model->setError({});
            });
            const QString open = qEnvironmentVariable("CLARP_SCREENSHOT_OPEN_PROCESSES");
            if (!open.isEmpty()) {
                QTimer::singleShot(600, rootWindow, [rootWindow, open] {
                    const QString name = open == QStringLiteral("sidebar")
                        ? QStringLiteral("sidebarProcessIndicator") : QStringLiteral("headerProcessIndicator");
                    // Delegates are only reachable through the visual tree.
                    auto* window = qobject_cast<QQuickWindow*>(rootWindow);
                    QList<QQuickItem*> pending{window != nullptr ? window->contentItem() : nullptr};
                    while (!pending.isEmpty()) {
                        QQuickItem* item = pending.takeLast();
                        if (item == nullptr) continue;
                        if (item->objectName() == name && item->isVisible() &&
                            item->property("total").toInt() > 1) {
                            QMetaObject::invokeMethod(item, "clicked");
                            return;
                        }
                        pending.append(item->childItems());
                    }
                    qCritical("No visible process indicator to open");
                    QCoreApplication::exit(EXIT_FAILURE);
                });
            }
        });
    }
    if (!screenshotPath.isEmpty() && controller != nullptr && !screenshotScenario.isEmpty()) {
        QTimer::singleShot(1'900, &application,
                           [controller, screenshotScenario] {
            QString session = controller->selectedSession();
            if (session.isEmpty() && (screenshotScenario == QStringLiteral("markdown") ||
                                      screenshotScenario == QStringLiteral("links") ||
                                      screenshotScenario == QStringLiteral("report") ||
                                      screenshotScenario == QStringLiteral("tool-spacing") ||
                                      screenshotScenario == QStringLiteral("preview-versions") ||
                                      screenshotScenario == QStringLiteral("team-messages"))) {
                session = QStringLiteral("markdown-fixture");
                controller->agents()->applySnapshot(
                    {{QStringLiteral("agents"),
                      QJsonArray{QJsonObject{
                          {QStringLiteral("agent_id"), QStringLiteral("fixture-agent")},
                          {QStringLiteral("session"), session},
                          {QStringLiteral("persona"), QStringLiteral("OPUS")},
                          {QStringLiteral("cwd"), qEnvironmentVariable("CLARP_SCREENSHOT_WORKSPACE")},
                          {QStringLiteral("model"), qEnvironmentVariable("CLARP_SCREENSHOT_MODEL")},
                          {QStringLiteral("effort"), qEnvironmentVariable("CLARP_SCREENSHOT_EFFORT")},
                          {QStringLiteral("status_text"), qEnvironmentVariable("CLARP_SCREENSHOT_STATUS")},
                          {QStringLiteral("backend"), QStringLiteral("local")},
                          {QStringLiteral("latest_state"), QStringLiteral("idle")},
                      }}}});
                {
                    const QSignalBlocker blockPaneSelection(controller->panes());
                    controller->panes()->setActiveSession(session);
                }
                emit controller->panes()->treeChanged();
                controller->requestComposerFocus(controller->panes()->activePaneId());
            }
            clarp::ConversationModel* model = controller->conversationForSession(session);
            if (session.isEmpty() || model == nullptr) {
                return;
            }
            if (screenshotScenario == QStringLiteral("loading")) {
                model->applyLog({{QStringLiteral("conversation_id"),
                                  QStringLiteral("screenshot-loading")},
                                 {QStringLiteral("turns"), QJsonArray{}},
                                 {QStringLiteral("latest_revision"), 0}},
                                clarp::ConversationModel::LoadKind::Tail);
                model->setLoading(true);
                return;
            }
            QJsonArray turns;
            if (screenshotScenario == QStringLiteral("streaming")) {
                turns = {
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-user")},
                                {QStringLiteral("role"), QStringLiteral("user")},
                                {QStringLiteral("text"), QStringLiteral("Explain the release state clearly.")},
                                {QStringLiteral("revision"), 1}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-live")},
                                {QStringLiteral("role"), QStringLiteral("assistant")},
                                {QStringLiteral("kind"), QStringLiteral("live")},
                                {QStringLiteral("text"), QStringLiteral("I checked the build, tests, and live preview. The current result is <spe")},
                                {QStringLiteral("revision"), 2}},
                };
            } else if (screenshotScenario == QStringLiteral("activity")) {
                turns = {
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-answer")},
                                {QStringLiteral("role"), QStringLiteral("assistant")},
                                {QStringLiteral("text"), QString{}},
                                {QStringLiteral("revision"), 3},
                                {QStringLiteral("activity_count"), 2},
                                {QStringLiteral("display_cells"),
                                 QJsonArray{
                                     QJsonObject{{QStringLiteral("title"), QStringLiteral("Read")},
                                                 {QStringLiteral("summary"), QStringLiteral("ConversationTimeline.swift")},
                                                 {QStringLiteral("status"), QStringLiteral("ok")}},
                                     QJsonObject{{QStringLiteral("title"), QStringLiteral("Test")},
                                                 {QStringLiteral("summary"), QStringLiteral("Native core and QML lint")},
                                                 {QStringLiteral("status"), QStringLiteral("ok")}},
                                 }}},
                };
            } else if (screenshotScenario == QStringLiteral("tool-spacing")) {
                controller->clearError();
                controller->setToolsVisible(true);
                turns = {
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-user")},
                                {QStringLiteral("role"), QStringLiteral("user")},
                                {QStringLiteral("text"), QStringLiteral("Make this easier to read and keep the tool calls compact.")},
                                {QStringLiteral("revision"), 1}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-tools")},
                                {QStringLiteral("role"), QStringLiteral("assistant")},
                                {QStringLiteral("text"), QStringLiteral("I found the extra padding around each tool row.")},
                                {QStringLiteral("revision"), 2},
                                {QStringLiteral("activity_count"), 3},
                                {QStringLiteral("display_cells"), QJsonArray{
                                    QJsonObject{{QStringLiteral("title"), QStringLiteral("Read")},
                                                {QStringLiteral("summary"), QStringLiteral("desktop/qml/components/MessageDelegate.qml")},
                                                {QStringLiteral("status"), QStringLiteral("ok")}},
                                    QJsonObject{{QStringLiteral("title"), QStringLiteral("Edit")},
                                                {QStringLiteral("summary"), QStringLiteral("Compact activity rows and larger text")},
                                                {QStringLiteral("status"), QStringLiteral("ok")},
                                                {QStringLiteral("lines"), QJsonArray{
                                                    QJsonObject{{QStringLiteral("kind"), QStringLiteral("diff_old")},
                                                                {QStringLiteral("text"), QStringLiteral("- implicitHeight: content.implicitHeight + 14")}},
                                                    QJsonObject{{QStringLiteral("kind"), QStringLiteral("diff_new")},
                                                                {QStringLiteral("text"), QStringLiteral("+ implicitHeight: content.implicitHeight + 6")}},
                                                }}},
                                    QJsonObject{{QStringLiteral("title"), QStringLiteral("Test")},
                                                {QStringLiteral("summary"), QStringLiteral("Sidebar visibility, composer focus, and layout")},
                                                {QStringLiteral("status"), QStringLiteral("ok")}},
                                }}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-command")},
                                {QStringLiteral("role"), QStringLiteral("assistant")},
                                {QStringLiteral("text"), QString{}},
                                {QStringLiteral("revision"), 3},
                                {QStringLiteral("tools"), QJsonArray{QJsonObject{
                                    {QStringLiteral("name"), QStringLiteral("Bash")},
                                    {QStringLiteral("summary"), QStringLiteral("Build the preview")},
                                    {QStringLiteral("command"), QStringLiteral("cmake --build desktop/build/dev --parallel 4")},
                                    {QStringLiteral("result"), QStringLiteral("Build complete.")},
                                    {QStringLiteral("status"), QStringLiteral("ok")},
                                }}}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-result")},
                                {QStringLiteral("role"), QStringLiteral("assistant")},
                                {QStringLiteral("text"), QStringLiteral("The sidebar can be fully hidden with **Ctrl+B**. Text is larger, and tool calls stay close to the reply.\n\nParagraphs still have breathing room. **Ctrl+K** opens commands from anywhere.")},
                                {QStringLiteral("revision"), 4}},
                };
            } else if (screenshotScenario == QStringLiteral("team-messages")) {
                controller->setActivityDisplayMode(0);
                turns = {
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("team-user")}, {QStringLiteral("role"), QStringLiteral("user")},
                        {QStringLiteral("text"), QStringLiteral("Can you verify the combined desktop update?")}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("team-sender")}, {QStringLiteral("role"), QStringLiteral("user")},
                        {QStringLiteral("origin"), QStringLiteral("agent")}, {QStringLiteral("sender_name"), QStringLiteral("C++ Agent")},
                        {QStringLiteral("sender_agent_id"), QStringLiteral("fixture-agent")}, {QStringLiteral("sender_session"), session},
                        {QStringLiteral("text"), QStringLiteral("The combined client is ready. All desktop checks passed, and the updater owns installation.")}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("team-tools")}, {QStringLiteral("role"), QStringLiteral("assistant")},
                        {QStringLiteral("text"), QStringLiteral("I checked the installed build and the new settings.")},
                        {QStringLiteral("timestamp"), QStringLiteral("2020-01-01T10:00:00Z")}, {QStringLiteral("activity_count"), 21}},
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("team-done")}, {QStringLiteral("role"), QStringLiteral("assistant")},
                        {QStringLiteral("timestamp"), QStringLiteral("2020-01-01T10:01:23Z")},
                        {QStringLiteral("text"), QStringLiteral("Verified. Reopen the preview when you are ready.")}}
                };
            } else if (screenshotScenario == QStringLiteral("markdown")) {
                turns = {
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("fixture-user")},
                                {QStringLiteral("role"), QStringLiteral("user")},
                                {QStringLiteral("text"),
                                 QStringLiteral("Why are the paragraphs hard to scan?")},
                                {QStringLiteral("revision"), 1}},
                    QJsonObject{
                        {QStringLiteral("id"), QStringLiteral("fixture-markdown")},
                        {QStringLiteral("role"), QStringLiteral("assistant")},
                        {QStringLiteral("text"),
                         QStringLiteral(
                             "The first paragraph should read as one complete thought. It can "
                             "wrap naturally when the pane is narrow.\n\n"
                             "The second paragraph is a new thought, so the blank Markdown line "
                             "must create visible breathing room.\n\n"
                             "A third paragraph makes the rhythm obvious. **Emphasis** and "
                             "`inline code` should still render correctly.\n\n"
                             "1. Lists remain structurally intact\n\n"
                             "2. Their numbering must not restart\n\n"
                             "## What changed\n\n"
                             "### Details\n\n"
                             "```cpp\nint main() {\n    return 0;\n}\n```\n\n"
                             "> A quoted remark stays quiet.\n\n"
                             "| Column | Value |\n|---|---|\n| build | clean |\n| tests | 26/26 |")},
                        {QStringLiteral("revision"), 2}},
                };
            } else if (screenshotScenario == QStringLiteral("links")) {
                controller->clearError();
                controller->setToolsVisible(true);
                turns = {
                    QJsonObject{{QStringLiteral("id"), QStringLiteral("links-user")},
                                {QStringLiteral("role"), QStringLiteral("user")},
                                {QStringLiteral("text"),
                                 QStringLiteral("Where do I read the release notes?")},
                                {QStringLiteral("revision"), 1}},
                    QJsonObject{
                        {QStringLiteral("id"), QStringLiteral("links-reply")},
                        {QStringLiteral("role"), QStringLiteral("assistant")},
                        {QStringLiteral("text"),
                         QStringLiteral(
                             "A bare URL autolinks: https://example.com/releases/v2?ref=chat\n\n"
                             "A labelled link works too: [the changelog](https://example.com/changelog)\n\n"
                             "So do host-only links (www.example.com) and mail (team@example.com).\n\n"
                             "`https://example.com/in-code` inside code must stay literal text.\n\n"
                             "Open: https://workstation-a.tailnet.example.ts.net:14443/final/")},
                        {QStringLiteral("revision"), 2},
                        {QStringLiteral("tools"), QJsonArray{QJsonObject{
                            {QStringLiteral("name"), QStringLiteral("Bash")},
                            {QStringLiteral("summary"), QStringLiteral("git push")},
                            {QStringLiteral("command"), QStringLiteral("git push -u origin HEAD")},
                            {QStringLiteral("status"), QStringLiteral("ok")},
                            // Verbatim output keeps its indentation while the URL anchors.
                            {QStringLiteral("result"), QStringLiteral(
                                "  branch published\n\tPR: https://example.com/pr/7 (review it)\n"
                                "  literal <tag> & \"quoted\" survive")}}}}},
                };
            } else if (screenshotScenario == QStringLiteral("long")) {
                for (int index = 0; index < 60; ++index) {
                    turns.append(QJsonObject{
                        {QStringLiteral("id"), QStringLiteral("fixture-%1").arg(index)},
                        {QStringLiteral("role"), index % 2 == 0 ? QStringLiteral("user")
                                                               : QStringLiteral("assistant")},
                        {QStringLiteral("text"),
                         QStringLiteral("Message %1 keeps a stable identity while history grows and the composer remains anchored.").arg(index + 1)},
                        {QStringLiteral("timestamp"), QStringLiteral("2026-09-04T17:%1:00Z").arg(index % 60, 2, 10, QLatin1Char('0'))},
                        {QStringLiteral("revision"), index + 1},
                    });
                }
            }
            if (!turns.isEmpty()) {
                model->applyLog({{QStringLiteral("conversation_id"),
                                  QStringLiteral("screenshot-fixture")},
                                 {QStringLiteral("turns"), turns},
                                 {QStringLiteral("latest_revision"), turns.size()},
                                 {QStringLiteral("has_more"),
                                  screenshotScenario == QStringLiteral("long")}},
                                clarp::ConversationModel::LoadKind::Tail);
                // Explicit opt-in only: normal screenshot/tests never call a model.
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TOOL_NARRATION"))
                    controller->toolNarrator()->setEnabled(true);
            }
        });
    }
    if (!screenshotPath.isEmpty()) {
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_VOICE_VIEWPORT"))
            startVoiceViewportSmokeCheck(application, rootWindow, controller);
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_OPEN_LINK")) {
            const QString fixtureLink = qEnvironmentVariable("CLARP_SCREENSHOT_OPEN_LINK");
            QTimer::singleShot(1800, &application, [controller, fixtureLink] {
                controller->openExternalLink(fixtureLink, controller->baseUrl());
            });
        }
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_READY_REPLY"))
            startReadyReplySmokeCheck(application, rootWindow, controller, screenshotPath);
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TRANSCRIPT_SCROLL"))
            startTranscriptScrollSmokeCheck(application, rootWindow, controller);
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TRANSCRIPT_SWITCH"))
            startTranscriptSwitchSmokeCheck(application, rootWindow, controller);
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_CONTEXT_KEYBOARD"))
            startKeyboardSmokeCheck(application, rootWindow, controller);
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_PAIR_SIDEBAR"))
            startPairSidebarSmokeCheck(application, rootWindow, controller);
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_SETTINGS_KEYBOARD") && rootWindow != nullptr) {
            // Deliver keys only to this isolated offscreen Qt window, never the desktop.
            if (QGuiApplication::platformName() != QStringLiteral("offscreen")) return EXIT_FAILURE;
            auto* keyboardCheck = new QTimer(&application);
            keyboardCheck->setInterval(80);
            QObject::connect(keyboardCheck, &QTimer::timeout, &application,
                [&application, rootWindow, keyboardCheck, step = 0]() mutable {
                const auto press = [rootWindow](Qt::Key key, Qt::KeyboardModifiers modifiers = {}) {
                    QKeyEvent down(QEvent::KeyPress, key, modifiers);
                    QKeyEvent up(QEvent::KeyRelease, key, modifiers);
                    QCoreApplication::sendEvent(rootWindow, &down);
                    QCoreApplication::sendEvent(rootWindow, &up);
                };
                const auto focused = [rootWindow](const QString& name) {
                    return rootWindow->activeFocusItem() != nullptr && rootWindow->activeFocusItem()->objectName() == name;
                };
                const auto require = [&application, step](bool condition) {
                    if (!condition) {
                        qCritical("Settings keyboard focus failed at step %d", step);
                        application.exit(EXIT_FAILURE);
                    }
                    return condition;
                };
                QObject* settings = rootWindow->findChild<QObject*>(QStringLiteral("settingsPanel"));
                if (!require(settings != nullptr)) return;
                switch (step++) {
                case 0:
                    press(Qt::Key_Comma, Qt::ControlModifier);
                    break;
                case 1:
                    if (!require(focused(QStringLiteral("setting-timestamps")))) return;
                    press(Qt::Key_End);
                    press(Qt::Key_Return);
                    break;
                case 2:
                    if (!require(settings->property("dialogOpen").toBool() && focused(QStringLiteral("settingsPrimaryProvider")))) return;
                    press(Qt::Key_Escape);
                    break;
                case 3:
                    if (!require(!settings->property("dialogOpen").toBool() && focused(QStringLiteral("setting-voice-routing")))) return;
                    press(Qt::Key_K, Qt::ControlModifier);
                    break;
                case 4: {
                    QObject* picker = rootWindow->findChild<QObject*>(QStringLiteral("quickSwitcher"));
                    if (!require(picker != nullptr && picker->property("visible").toBool())) return;
                    press(Qt::Key_Escape);
                    break;
                }
                case 5:
                    if (!require(focused(QStringLiteral("setting-voice-routing")))) return;
                    press(Qt::Key_Escape);
                    break;
                case 6:
                    if (!require(rootWindow->property("selectedSurface").toString() == QStringLiteral("chats")
                                 && focused(QStringLiteral("paneComposerEditor")))) return;
                    press(Qt::Key_Comma, Qt::ControlModifier);
                    break;
                case 7:
                    if (!require(focused(QStringLiteral("setting-voice-routing")))) return;
                    press(Qt::Key_Home);
                    break;
                default:
                    if (!require(focused(QStringLiteral("setting-timestamps")))) return;
                    rootWindow->setProperty("settingsKeyboardVerified", true);
                    keyboardCheck->stop();
                }
            });
            QTimer::singleShot(2'050, keyboardCheck, [keyboardCheck] { keyboardCheck->start(); });
        }
        const int sidebarWidth = qEnvironmentVariableIntValue("CLARP_SCREENSHOT_SIDEBAR_WIDTH");
        if (sidebarWidth > 0 && rootWindow != nullptr) {
            QTimer::singleShot(1'950, &application, [rootWindow, sidebarWidth] {
                rootWindow->setProperty("sidebarExpandedWidth", sidebarWidth);
            });
        }
        const int sidebarToggles = qEnvironmentVariableIntValue("CLARP_SCREENSHOT_SIDEBAR_TOGGLES");
        if (sidebarToggles > 0 && rootWindow != nullptr) {
            QTimer::singleShot(2'000, &application, [rootWindow, sidebarToggles] {
                rootWindow->setProperty("sidebarVisible", true);
                for (int index = 0; index < sidebarToggles; ++index) {
                    if (sidebarToggles == 2 && index == 0) {
                        // Hide from the header, then restore with the same
                        // command used by Ctrl+B. Both must share one state.
                        QObject* button = rootWindow->findChild<QObject*>(
                            QStringLiteral("sidebarHideButton"));
                        if (button != nullptr) {
                            QMetaObject::invokeMethod(button, "clicked");
                        }
                        continue;
                    }
                    QMetaObject::invokeMethod(rootWindow, "runCommand",
                                              Q_ARG(QVariant, QStringLiteral("sidebar")));
                }
            });
        }
        if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_EXPAND_TOOLS") && rootWindow != nullptr) {
            QTimer::singleShot(2'100, &application, [&application, rootWindow, screenshotScenario] {
                QList<QQuickItem*> pending{rootWindow->contentItem()};
                while (!pending.isEmpty()) {
                    QQuickItem* item = pending.takeLast();
                    pending.append(item->childItems());
                    if (item->objectName() == QStringLiteral("toolCard") ||
                        item->objectName() == QStringLiteral("displayCellCard")) {
                        item->setProperty("expanded", true);
                        if (screenshotScenario == QStringLiteral("tool-spacing") &&
                            item->objectName() == QStringLiteral("displayCellCard") &&
                            item->property("title").toString() == QStringLiteral("Edit") &&
                            item->property("lines").value<QJSValue>()
                                    .property(QStringLiteral("length")).toInt() != 2) {
                            qCritical("Native activity details were lost during QML conversion");
                            application.exit(EXIT_FAILURE);
                        }
                    }
                }
            });
        }
        const int requestedDelay = qEnvironmentVariableIntValue("CLARP_SCREENSHOT_DELAY_MS");
        const int captureDelay = requestedDelay > 0 ? std::clamp(requestedDelay, 2'400, 60'000)
            : qEnvironmentVariableIsSet("CLARP_SCREENSHOT_READY_REPLY") ? 3'000
            : qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TRANSCRIPT_SCROLL") ? 8'500
            : qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TRANSCRIPT_SWITCH") ? 6'500
            : qEnvironmentVariableIsSet("CLARP_SCREENSHOT_CONTEXT_KEYBOARD") ? 4'600
            : qEnvironmentVariableIsSet("CLARP_SCREENSHOT_SETTINGS_KEYBOARD") ? 3'300
            : screenshotScenario.isEmpty() ? 2'000 : 2'400;
        QTimer::singleShot(captureDelay, &application, [&application, rootWindow, screenshotPath, sidebarToggles, sidebarWidth, controller, restoreDesktop, restoreSession] {
            if (rootWindow != nullptr) {
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_VOICE_VIEWPORT") && !rootWindow->property("voiceViewportVerified").toBool()) {
                    qCritical("Voice viewport verification did not complete"); application.exit(EXIT_FAILURE); return;
                }
                if (restoreDesktop && (!controller || controller->selectedSession() != restoreSession || application.property("clarpLaunchMode").toBool())) {
                    qCritical("Update relaunch did not retain the exact conversation or entered new-agent mode");
                    application.exit(EXIT_FAILURE); return;
                }
                if (restoreDesktop) qInfo("Update relaunch preserved session=%s without new-agent mode", qPrintable(restoreSession));
                if (restoreDesktop && qEnvironmentVariableIsSet("CLARP_ADOPTION_TRACE")) {
                    const QString pane = controller->panes()->activePaneId();
                    const QByteArray draft = controller->paneDraft(pane, restoreSession).toUtf8();
                    QSaveFile trace(qEnvironmentVariable("CLARP_ADOPTION_TRACE"));
                    if (trace.open(QIODevice::WriteOnly)) {
                        trace.write(QJsonDocument(QJsonObject{{"session", controller->selectedSession()},
                            {"host", controller->baseUrl()}, {"pane_session", controller->panes()->activeSession()},
                            {"draft_sha256", QString::fromLatin1(QCryptographicHash::hash(draft, QCryptographicHash::Sha256).toHex())},
                            {"attachments", controller->composerAttachments(pane, restoreSession).size()},
                            {"launch_mode", application.property("clarpLaunchMode").toBool()}}).toJson());
                        trace.commit();
                    }
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_MINIMAL_UI")) {
                    auto* button = rootWindow->findChild<QQuickItem*>(QStringLiteral("sidebarHideButton"));
                    const bool minimal = qEnvironmentVariableIntValue("CLARP_SCREENSHOT_MINIMAL_UI") != 0;
                    if (button == nullptr || button->isVisible() == minimal) {
                        qCritical("Minimal UI did not control the sidebar chevron");
                        application.exit(EXIT_FAILURE); return;
                    }
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_READY_REPLY") &&
                    !rootWindow->property("readyReplyVerified").toBool()) {
                    qCritical("Ready reply verification did not complete");
                    application.exit(EXIT_FAILURE); return;
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TRANSCRIPT_SWITCH") &&
                    !rootWindow->property("transcriptSwitchVerified").toBool()) {
                    qCritical("Transcript switch verification did not complete");
                    application.exit(EXIT_FAILURE); return;
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TRANSCRIPT_SCROLL") &&
                    !rootWindow->property("transcriptScrollVerified").toBool()) {
                    qCritical("Transcript scroll verification did not complete");
                    application.exit(EXIT_FAILURE); return;
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_CONTEXT_KEYBOARD") &&
                    !rootWindow->property("contextKeyboardVerified").toBool()) {
                    qCritical("Context keyboard verification did not complete");
                    application.exit(EXIT_FAILURE);
                    return;
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_SETTINGS_KEYBOARD") &&
                    !rootWindow->property("settingsKeyboardVerified").toBool()) {
                    qCritical("Settings keyboard verification did not complete");
                    application.exit(EXIT_FAILURE);
                    return;
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_TOOL_NARRATION")) {
                    QList<QQuickItem*> remaining{rootWindow->contentItem()};
                    int translatedRows = 0;
                    while (!remaining.isEmpty()) {
                        QQuickItem* item = remaining.takeLast();
                        remaining.append(item->childItems());
                        if (item->objectName() == QStringLiteral("activityExplanationText") &&
                            item->isVisible()) {
                            const QString text = item->property("text").toString();
                            // A failed row now hides this item and shows its tool
                            // call instead, so only the waiting dots can appear here.
                            if (!text.isEmpty() && text != QStringLiteral(".") && text != QStringLiteral("..")
                                && text != QStringLiteral("…")) ++translatedRows;
                        }
                    }
                    if (translatedRows < 4) {
                        qCritical("Expected four real translated activity rows before capture");
                        application.exit(EXIT_FAILURE);
                        return;
                    }
                }
                if (sidebarToggles > 0) {
                    const auto* rail = rootWindow->findChild<QQuickItem*>(QStringLiteral("sidebarRail"));
                    const auto* surface = rootWindow->findChild<QQuickItem*>(QStringLiteral("workspaceSurface"));
                    const bool shown = sidebarToggles % 2 == 0;
                    if (rail == nullptr || surface == nullptr || rail->isVisible() != shown ||
                        (shown && rail->width() < 208) ||
                        (shown && sidebarWidth > 0 && qAbs(rail->width() - sidebarWidth) > 1) ||
                        (!shown && (surface->x() != 0 ||
                                    qAbs(surface->width() - surface->parentItem()->width()) > 1))) {
                        qCritical("Sidebar toggle did not restore visibility and workspace geometry");
                        application.exit(EXIT_FAILURE);
                        return;
                    }
                }
                if (qEnvironmentVariableIsSet("CLARP_SCREENSHOT_REQUIRE_COMPOSER_FOCUS") &&
                    (rootWindow->activeFocusItem() == nullptr ||
                     rootWindow->activeFocusItem()->objectName() !=
                         QStringLiteral("paneComposerEditor"))) {
                    qCritical("The active pane composer did not own focus");
                    application.exit(EXIT_FAILURE);
                    return;
                }
                rootWindow->grabWindow().save(screenshotPath);
            }
            application.quit();
        });
    }

    return application.exec();
}
