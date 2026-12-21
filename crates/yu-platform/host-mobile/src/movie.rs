//! Android 外置影片后端:**FFmpeg 软解优先,系统媒体栈兜底**。
//!
//! 两条路的覆盖面正好互补:
//!
//! - libav:APK 内置的全量 FFmpeg,容器/编码覆盖最广,且与桌面同一套解码器;
//! - MediaCodec:MP4/MKV/WebM/TS 容器 + H.264/H.265/VP8/VP9/AV1(硬解)。
//!
//! YU-RIS 5xx 的 OP/ED 是 ASF + VC-1,系统栈必然打不开;桌面能播是因为
//! 桌面注入的是 `yu-movie-ffmpeg`(系统 ffmpeg 子进程)。`auto` 先走 FFmpeg,
//! 打不开再换 MediaCodec;两者都失败由引擎回退内置 pl_mpeg。`media` /
//! `ffmpeg` 是强制选项(不兜底),`builtin` 只走内置。

use std::path::PathBuf;

use yu_log::{Boundary, Diag};
use yu_movie_android::AndroidMovieHost;
use yu_movie_libav::LibavMovieHost;
use yu_rt::event::{MovieAudioInfo, MovieFrame, MovieGeometry, MovieHost};

use crate::MovieRoute;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Active {
    MediaCodec,
    Libav,
}

/// 组合后端。
pub struct AndroidMovieHosts {
    mc: AndroidMovieHost,
    libav: LibavMovieHost,
    active: Option<Active>,
    /// 用户选择的实现路由:auto=组合,media=只系统栈,ffmpeg=只内置软解。
    route: MovieRoute,
}

impl AndroidMovieHosts {
    /// 按「视频解码」设置选择实现:auto / 仅系统媒体栈 / 仅外置 FFmpeg。
    ///
    /// `temp_dir`:app 私有 cache 目录(宿主从 `getCacheDir()` 传入)。
    #[must_use]
    pub fn with_route(temp_dir: PathBuf, route: MovieRoute) -> Self {
        Self {
            mc: AndroidMovieHost::new(temp_dir.clone()),
            libav: LibavMovieHost::new(temp_dir),
            active: None,
            route,
        }
    }

    fn active_mut(&mut self) -> Option<&mut (dyn MovieHost + '_)> {
        match self.active {
            Some(Active::MediaCodec) => Some(&mut self.mc),
            Some(Active::Libav) => Some(&mut self.libav),
            None => None,
        }
    }

    fn open_mc(&mut self, file: &[u8], bytes: &[u8]) -> Result<(), Diag> {
        self.mc.open(file, bytes)?;
        self.active = Some(Active::MediaCodec);
        Ok(())
    }

    fn open_libav(&mut self, file: &[u8], bytes: &[u8]) -> Result<(), Diag> {
        self.libav.open(file, bytes)?;
        self.active = Some(Active::Libav);
        Ok(())
    }

    /// auto:**软解(全量 FFmpeg)→ 硬解(MediaCodec)→ 内置 pl_mpeg(引擎兜底)**。
    ///
    /// 软解优先(2026-11-29):APK 内置的是全量 FFmpeg,与桌面同一套解码器,
    /// 行为可预期;系统媒体栈只在软解打不开时兜底,避免机型解码器差异
    /// (尤其音频)导致“同一部片有的人有声音、有的人没有”。
    fn open_auto(&mut self, file: &[u8], bytes: &[u8]) -> Result<(), Diag> {
        // warn:选路决定「哪个解码器在跑」,是无声排查的第一手证据;
        // 发布档(logcat 门槛 Warn)也要看得到。
        log::warn!(
            target: "yu-kernel",
            "[movie] 路由=auto:先试 FFmpeg 软解(全量组件):{}",
            String::from_utf8_lossy(file)
        );
        match self.open_libav(file, bytes) {
            Ok(()) => {
                // 软解有画面但一条音轨都没解开时,再试系统栈(有些机型的
                // 厂商解码器反而能出声音);两边都没音频就保留软解画面。
                if self.libav.audio_declared_but_missing() {
                    log::warn!(
                        target: "yu-kernel",
                        "[movie] FFmpeg 有音轨但没有可用音频解码器,尝试系统解码:{}",
                        String::from_utf8_lossy(file)
                    );
                    match self.open_mc(file, bytes) {
                        Ok(()) => {
                            if self.mc.audio_declared_but_missing() {
                                log::warn!(
                                    target: "yu-kernel",
                                    "[movie] 系统解码也没有可用音频,保留 FFmpeg 画面"
                                );
                                self.mc.close();
                                self.active = Some(Active::Libav);
                            } else {
                                log::warn!(
                                    target: "yu-kernel",
                                    "[movie] 已切到系统解码:软解无音频、硬解有音频({})",
                                    String::from_utf8_lossy(file)
                                );
                                self.libav.close();
                            }
                        }
                        Err(error) => {
                            log::info!(
                                target: "yu-kernel",
                                "[movie] 系统解码也打不开,保留 FFmpeg 画面: {error}"
                            );
                            self.mc.close();
                            self.active = Some(Active::Libav);
                        }
                    }
                } else {
                    log::warn!(
                        target: "yu-kernel",
                        "[movie] 路由=auto 选定:FFmpeg 软解{}",
                        if self.libav.audio_ready_hint() {
                            "(含可用音轨)"
                        } else {
                            "(本片无音轨)"
                        }
                    );
                }
                Ok(())
            }
            Err(libav_error) => {
                log::warn!(
                    target: "yu-kernel",
                    "[movie] FFmpeg 软解打不开 {}，尝试系统解码: {libav_error}",
                    String::from_utf8_lossy(file)
                );
                self.libav.close();
                self.active = None;
                match self.open_mc(file, bytes) {
                    Ok(()) => {
                        if self.mc.audio_declared_but_missing() {
                            log::warn!(
                                target: "yu-kernel",
                                "[movie] 系统解码有音轨但本机没有对应解码器,本片将无声:{}",
                                String::from_utf8_lossy(file)
                            );
                        }
                        Ok(())
                    }
                    Err(_) => {
                        // 两条外置都失败:交给引擎 auto 回退内置 pl_mpeg。
                        log::warn!(
                            target: "yu-kernel",
                            "[movie] 软解与系统解码都失败,回退内置 pl_mpeg(仅 MPEG-1):{}",
                            String::from_utf8_lossy(file)
                        );
                        self.active = None;
                        Err(Diag::recoverable("movie.decode", Boundary::Platform)
                            .with_detail(libav_error.detail.clone()))
                    }
                }
            }
        }
    }
}

impl MovieHost for AndroidMovieHosts {
    fn open(&mut self, file: &[u8], bytes: &[u8]) -> Result<(), Diag> {
        self.close();
        match self.route {
            MovieRoute::Auto => self.open_auto(file, bytes),
            MovieRoute::SystemOnly => {
                // warn:用户显式选的路由,决定「用哪个解码器」;
                // 无声排查第一句就要看它(发布档也要可见)。
                log::warn!(
                    target: "yu-kernel",
                    "[movie] 视频解码=系统媒体栈(仅 MediaCodec),不启用 FFmpeg 软解"
                );
                self.open_mc(file, bytes)?;
                if self.mc.audio_declared_but_missing() {
                    log::warn!(
                        target: "yu-kernel",
                        "[movie] 系统解码有音轨但本机没有对应解码器,本片将无声:{}",
                        String::from_utf8_lossy(file)
                    );
                }
                Ok(())
            }
            MovieRoute::FfmpegOnly => {
                log::warn!(
                    target: "yu-kernel",
                    "[movie] 视频解码=外置 FFmpeg(全量软解)"
                );
                self.open_libav(file, bytes)?;
                if self.libav.audio_declared_but_missing() {
                    log::warn!(
                        target: "yu-kernel",
                        "[movie] FFmpeg 有音轨但没有可用音频解码器,本片将无声:{}",
                        String::from_utf8_lossy(file)
                    );
                }
                Ok(())
            }
        }
    }

    fn set_playing(&mut self, playing: bool) -> Result<(), Diag> {
        match self.active_mut() {
            Some(host) => host.set_playing(playing),
            None => Ok(()),
        }
    }

    fn set_volume(&mut self, volume: i64) {
        if let Some(host) = self.active_mut() {
            host.set_volume(volume);
        }
    }

    fn set_geometry(&mut self, geometry: MovieGeometry) {
        if let Some(host) = self.active_mut() {
            host.set_geometry(geometry);
        }
    }

    fn is_playing(&mut self) -> bool {
        self.active_mut().is_some_and(|host| host.is_playing())
    }

    fn media_size(&mut self) -> Option<(u32, u32)> {
        self.active_mut().and_then(|host| host.media_size())
    }

    fn frame(&mut self, now_ms: u64) -> Option<MovieFrame<'_>> {
        self.active_mut()?.frame(now_ms)
    }

    fn take_frame(&mut self, now_ms: u64) -> Option<(u32, u32, Vec<u8>)> {
        self.active_mut()?.take_frame(now_ms)
    }

    fn recycle_frame_buffer(&mut self, rgba: Vec<u8>) {
        if let Some(host) = self.active_mut() {
            host.recycle_frame_buffer(rgba);
        }
    }

    fn take_audio(&mut self, out: &mut Vec<i16>) -> Option<MovieAudioInfo> {
        self.active_mut()?.take_audio(out)
    }

    fn take_audio_limited(
        &mut self,
        out: &mut Vec<i16>,
        max_frames: usize,
    ) -> Option<MovieAudioInfo> {
        self.active_mut()?.take_audio_limited(out, max_frames)
    }

    fn audio_written_pts(&self) -> Option<f64> {
        // 必须转发:复合后端的默认实现返回 None,引擎会误判「本片无音轨」
        // 而回退墙钟。真机日志实测 `时钟=无` 就是漏了这一步。
        match self.active {
            Some(Active::MediaCodec) => self.mc.audio_written_pts(),
            Some(Active::Libav) => self.libav.audio_written_pts(),
            None => None,
        }
    }

    fn set_av_clock(&mut self, clock_ms: Option<u64>) {
        if let Some(host) = self.active_mut() {
            host.set_av_clock(clock_ms);
        }
    }

    fn backend_label(&self) -> &'static str {
        match self.active {
            Some(Active::MediaCodec) => "android(mediacodec)",
            Some(Active::Libav) => "android(libav)",
            None => "android(none)",
        }
    }

    fn close(&mut self) {
        self.mc.close();
        self.libav.close();
        self.active = None;
    }
}

#[cfg(test)]
mod tests {
    // 组合后端的路由没有平台无关的纯函数可单测;容器识别已删除
    // (auto 改为软解优先,不再按容器魔数预选硬解)。
}
