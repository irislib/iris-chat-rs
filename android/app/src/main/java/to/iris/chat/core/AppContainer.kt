package to.iris.chat.core

import android.content.Context
import java.security.SecureRandom
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import to.iris.chat.account.AndroidKeystoreSecretStore
import to.iris.chat.nearby.IrisNearbyService
import to.iris.chat.calls.IrisCallRuntime
import to.iris.chat.push.AndroidBackgroundDelivery

class AppContainer(context: Context) {
    private val appContext = context.applicationContext
    private val applicationScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    val secureSecretStore: AndroidKeystoreSecretStore = AndroidKeystoreSecretStore()
    val internalCallAnswerToken: String =
        ByteArray(16).also { SecureRandom().nextBytes(it) }.joinToString("") { "%02x".format(it) }
    val appManager: AppManager
    val nearbyIrisService: IrisNearbyService
    val callRuntime: IrisCallRuntime
    val backgroundDelivery: AndroidBackgroundDelivery

    init {
        appManager =
            AppManager(
                context = appContext,
                applicationScope = applicationScope,
                secureSecretStore = secureSecretStore,
            )
        nearbyIrisService = IrisNearbyService(appContext)
        nearbyIrisService.observeAppState(appManager.state, applicationScope, appManager.appForegrounded)
        appManager.setFipsNearbyPeersPublisher(nearbyIrisService::applyFipsPeerSnapshot)
        callRuntime = IrisCallRuntime(appContext, appManager, applicationScope)
        backgroundDelivery = AndroidBackgroundDelivery(appContext, appManager, applicationScope)
    }

    companion object {
        const val EXTRA_CALL_ANSWER_TOKEN = "to.iris.chat.CALL_ANSWER_TOKEN"
    }
}
