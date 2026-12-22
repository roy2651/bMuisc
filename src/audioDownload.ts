// 下载与播放互不依赖。进度只在当前会话按曲目共享，切换页面或歌单仍可见。
import { revealItemInDir } from '@tauri-apps/plugin-opener';
import { create } from 'zustand';
import { saveAudio } from './api';
import { keyOf, usePlayer, type LibTrack, type TrackKey } from './store';

interface Downloads {
  progress: Partial<Record<TrackKey, number>>;
  download(item: LibTrack): Promise<void>;
}

export const useDownloads = create<Downloads>((set, get) => ({
  progress: {},
  async download(item) {
    const key = keyOf(item);
    if (get().progress[key] !== undefined) return;
    const { notify } = usePlayer.getState();
    const title = typeof item.title === 'string' && item.title ? item.title : item.bvid;
    const chars = [...title];
    const name = chars.length > 32 ? `${chars.slice(0, 32).join('')}…` : title;
    let active = true;
    const report = (percent: number) => {
      // 迟到的进度不能重新挂起已结束的下载，或覆盖用户发起的重试。
      if (active) set((s) => ({ progress: { ...s.progress, [key]: percent } }));
    };
    report(0);
    try {
      const path = await saveAudio(item.bvid, item.cid, title, report);
      notify(`《${name}》已保存到系统「下载」文件夹`, {
        label: '在文件夹中显示',
        run: () => void revealItemInDir(path).catch(() => notify('无法打开文件夹，请在系统「下载」文件夹中查看')),
      });
    } catch (e) {
      const reason = typeof e === 'string' && e ? `：${e}` : '';
      notify(`《${name}》下载失败${reason}`, { label: '重试', run: () => void get().download(item) });
    } finally {
      active = false;
      const progress = { ...get().progress };
      delete progress[key];
      set({ progress });
    }
  },
}));
