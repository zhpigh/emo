import { webview } from '@kit.ArkWeb';
import emoMobileNapi from 'libemo_mobile_napi.so';

/**
 * Bridge object exposed to `shared-ui/mobile-bridge.js` as `window.emoNative`.
 * Delegates identically into the shared Rust `libemo_mobile_core.so` JSON-RPC dispatcher.
 */
class EmoNativeProxy {
  dispatchJson(requestJson: string): string {
    return emoMobileNapi.dispatchJson(requestJson);
  }

  version(): string {
    return emoMobileNapi.version();
  }
}

@Entry
@Component
struct Index {
  private readonly controller: webview.WebviewController = new webview.WebviewController();
  private readonly nativeProxy: EmoNativeProxy = new EmoNativeProxy();
  @StorageLink('emoIsDesktop2in1') isDesktop2in1: boolean = false;
  @StorageLink('emoWindowWidth') windowWidth: number = 0;

  onBackPress(): boolean {
    try {
      this.controller.runJavaScript('window.emoMobileHandleBack ? window.emoMobileHandleBack() : false');
    } catch (_err) {
      // Fall through to default system back navigation if WebView is not ready.
    }
    return false;
  }

  private notifyLayoutMode(): void {
    const mode = this.isDesktop2in1 ? 'harmonyos-pc' : 'harmonyos-mobile';
    try {
      this.controller.runJavaScript(
        `document.documentElement.dataset.hostFormFactor='${mode}';`
      );
    } catch (_err) {
      // Safe no-op before initial WebView load finishes.
    }
  }

  build() {
    Column() {
      Web({ src: $rawfile('shared-ui/index.html'), controller: this.controller })
        .width('100%')
        .height('100%')
        .javaScriptAccess(true)
        // Enforce zero-disk-body boundary at the ArkWeb layer: disable WebView disk persistence.
        .domStorageAccess(false)
        .databaseAccess(false)
        .fileAccess(false)
        .geolocationAccess(false)
        .mixedMode(MixedMode.None)
        .cacheMode(CacheMode.None)
        .javaScriptProxy({
          object: this.nativeProxy,
          name: 'emoNative',
          methodList: ['dispatchJson', 'version'],
          controller: this.controller
        })
        .onPageEnd(() => {
          this.notifyLayoutMode();
        })
        .onLoadIntercept((event) => {
          const url: string = event.data.getRequestUrl();
          // Allow only bundled local rawfile UI assets; block arbitrary external navigation.
          if (url.startsWith('resource://rawfile/shared-ui/')) {
            return false;
          }
          return true;
        })
    }
    .width('100%')
    .height('100%')
    .backgroundColor(this.isDesktop2in1 ? '#F5F5F5' : '#F6F6F8')
    .expandSafeArea([SafeAreaType.SYSTEM], [SafeAreaEdge.TOP, SafeAreaEdge.BOTTOM])
  }
}
