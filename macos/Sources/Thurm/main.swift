import AppKit
import Darwin

// Ignore SIGPIPE process-wide so broken sockets or pipes return EPIPE instead of killing the app.
signal(SIGPIPE, SIG_IGN)

// Entry point. The app is built without a nib: the menu is created in AppDelegate.
let app = NSApplication.shared
let appDelegate = AppDelegate()
app.delegate = appDelegate
MenuBarController.shared.applyConfig(AppConfig.load(), application: app)
app.run()
