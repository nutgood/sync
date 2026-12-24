export function packageType(file:{name:string;media?:string|null}){
  const mime=file.media?.split(";")[0].toLowerCase();
  if(/\.epub$/i.test(file.name) || mime==="application/epub+zip")return "epub";
  if(/\.(pages|numbers)$/i.test(file.name) || /\.key$/i.test(file.name) && !mime?.startsWith("text/"))return "iwork";
  if(/\.cbz$/i.test(file.name) || mime==="application/vnd.comicbook+zip")return "cbz";
  if(/\.zip$/i.test(file.name) || mime==="application/zip" || mime==="application/x-zip-compressed")return "zip";
}

const types:Record<string,string>={
  jpg:"jpeg",jpeg:"jpeg",png:"png",gif:"gif",avif:"avif",webp:"webp",bmp:"bmp",
};

export function picture(name:string){
  const suffix=name.split(".").pop()?.toLowerCase()??"";
  if(Object.hasOwn(types,suffix))return "image/"+types[suffix];
}
export type PackageType=NonNullable<ReturnType<typeof packageType>>;
