import { AbilityConstant, UIAbility, Want } from '@kit.AbilityKit';
import { window } from '@kit.ArkUI';
import { deviceInfo } from '@kit.BasicServicesKit';
import { hilog } from '@kit.PerformanceAnalysisKit';

const DOMAIN = 0x0000;
const TAG = 'EmoEntryAbility';

export default class EntryAbility extends UIAbility {
  onCreate(_want: Want, _launchParam: AbilityConstant.LaunchParam): void {
    const isDesktop2in1 = deviceInfo.deviceType === '2in1';
    AppStorage.setOrCreate('emoIsDesktop2in1', isDesktop2in1);
    hilog.info(DOMAIN, TAG, 'emo HarmonyOS NEXT EntryAbility onCreate (deviceType=%{public}s)', deviceInfo.deviceType);
  }

  onWindowStageCreate(windowStage: window.WindowStage): void {
    const isDesktop2in1 = deviceInfo.deviceType === '2in1';
    windowStage.getMainWindow((err, win) => {
      if (!err && win) {
        win.setWindowSystemBarProperties({
          statusBarColor: '#F6F6F8',
          statusBarContentColor: '#111B21',
          navigationBarColor: '#F6F6F8',
          navigationBarContentColor: '#111B21'
        });

        // HarmonyOS PC (2in1): enable free-form desktop window ergonomics and immersive titlebar.
        if (isDesktop2in1) {
          try {
            win.setWindowDecorVisible(false);
            win.setWindowDecorHeight(40);
            win.setWindowLimits({
              minWidth: 680,
              minHeight: 540
            });
            win.resize(1240, 820).catch((resizeErr: Error) => {
              hilog.warn(DOMAIN, TAG, '2in1 initial resize skipped: %{public}s', String(resizeErr));
            });
          } catch (pcErr) {
            hilog.warn(DOMAIN, TAG, '2in1 desktop window setup skipped: %{public}s', String(pcErr));
          }
        }

        const props = win.getWindowProperties();
        if (props && props.windowRect) {
          AppStorage.setOrCreate('emoWindowWidth', props.windowRect.width);
          AppStorage.setOrCreate('emoWindowHeight', props.windowRect.height);
        }

        win.on('windowSizeChange', (size: window.Size) => {
          AppStorage.setOrCreate('emoWindowWidth', size.width);
          AppStorage.setOrCreate('emoWindowHeight', size.height);
        });
      }
    });

    windowStage.loadContent('pages/Index', (err) => {
      if (err.code) {
        hilog.error(DOMAIN, TAG, 'Failed to load pages/Index: %{public}s', JSON.stringify(err));
      }
    });
  }

  onDestroy(): void {
    hilog.info(DOMAIN, TAG, 'emo HarmonyOS NEXT EntryAbility onDestroy');
  }
}
