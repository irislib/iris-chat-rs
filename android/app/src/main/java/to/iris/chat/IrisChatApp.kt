package to.iris.chat

import android.app.Application
import android.content.ComponentCallbacks2
import to.iris.chat.core.AccountImageSession
import to.iris.chat.core.AppContainer
import to.iris.chat.push.PushNotificationProbe

class IrisChatApp : Application() {
    lateinit var container: AppContainer
        private set

    override fun onCreate() {
        super.onCreate()
        PushNotificationProbe.purgeInRelease(this)
        container = AppContainer(this)
    }

    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        if (level >= ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN) {
            AccountImageSession.trimMemory()
        }
    }
}
