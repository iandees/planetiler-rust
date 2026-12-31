import java.io.BufferedOutputStream;
import java.io.DataOutputStream;
import java.io.FileOutputStream;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.regex.Pattern;
import java.util.stream.Collectors;
import org.maplibre.mlt.converter.ColumnMapping;
import org.maplibre.mlt.converter.ColumnMappingConfig;
import org.maplibre.mlt.converter.ConversionConfig;
import org.maplibre.mlt.converter.FeatureTableOptimizations;
import org.maplibre.mlt.converter.MltConverter;
import org.maplibre.mlt.data.Feature;
import org.maplibre.mlt.data.Layer;
import org.maplibre.mlt.data.MVTFeature;
import org.maplibre.mlt.data.MapboxVectorTile;
import org.maplibre.mlt.decoder.MltDecoder;

/**
 * Encodes tiles with the Java MLT encoder, configured like Java Planetiler's JavaMltTileEncoder, so the Rust MLT
 * encoder can be compared byte-for-byte on the same input. The input is written by
 * {@code mlt_reference dump <in.mbtiles> <out.dump>}, so only the MLT library is needed
 * ({@code org.maplibre:mlt:0.0.13} and its dependencies).
 *
 * <p>Usage: {@code java -cp "<jars>/*" MltReference.java encode <in.dump> <out.bin> [fsst] [fastpfor] [tessellate]
 * [outline] [reorder] [shareddict] [excludeids]}. Output: for each tile, big-endian ints z, x, y, length followed by
 * the MLT bytes.
 *
 * <p>{@code java -cp "<jars>/*" MltReference.java decode <tiles.bin>} decodes MLT tiles written in the same format
 * with the Java MLT decoder and prints one line per feature (for comparing decoded content).
 */
public class MltReference {
  private static final Pattern MATCH_ALL = Pattern.compile(".*");
  private static final ColumnMappingConfig EMPTY_COLUMN_MAPPING = new ColumnMappingConfig();

  public static void main(String[] args) throws Exception {
    if (args[0].equals("decode")) {
      decode(Path.of(args[1]));
      return;
    }
    Set<String> opts = Set.of(args).stream().collect(Collectors.toSet());
    boolean fsst = opts.contains("fsst");
    boolean fastpfor = opts.contains("fastpfor");
    boolean tessellate = opts.contains("tessellate");
    boolean outline = opts.contains("outline");
    boolean reorder = opts.contains("reorder");
    boolean sharedDict = opts.contains("shareddict");
    boolean includeIds = !opts.contains("excludeids");
    try (
      var out = new DataOutputStream(new BufferedOutputStream(new FileOutputStream(args[2])))
    ) {
      var in = new java.io.DataInputStream(
        new java.io.BufferedInputStream(new java.io.FileInputStream(args[1])));
      int count = 0;
      while (in.available() > 0) {
        int z = in.readInt(), x = in.readInt(), y = in.readInt();
        byte[] mlt = encode(readTile(in), includeIds, fsst, fastpfor, tessellate, outline, reorder, sharedDict);
        out.writeInt(z);
        out.writeInt(x);
        out.writeInt(y);
        out.writeInt(mlt.length);
        out.write(mlt);
        count++;
      }
      System.err.println("encoded " + count + " tiles");
    }
  }

  private static String readString(java.io.DataInputStream in) throws Exception {
    return new String(in.readNBytes(in.readInt()), java.nio.charset.StandardCharsets.UTF_8);
  }

  private static MapboxVectorTile readTile(java.io.DataInputStream in) throws Exception {
    var reader = new org.locationtech.jts.io.WKTReader();
    List<Layer> layers = new ArrayList<>();
    for (int remaining = in.readInt(); remaining > 0; remaining--) {
      String name = readString(in);
      List<Feature> features = new ArrayList<>();
      for (int n = in.readInt(); n > 0; n--) {
        long id = in.readLong();
        var geometry = reader.read(readString(in));
        Map<String, Object> properties = new LinkedHashMap<>();
        for (int p = in.readInt(); p > 0; p--) {
          String key = readString(in);
          String kind = readString(in);
          String text = readString(in);
          properties.put(key, switch (kind) {
            case "i" -> (Object) Long.parseLong(text);
            case "b" -> (Object) Boolean.parseBoolean(text);
            case "f" -> (Object) Float.parseFloat(text);
            case "d" -> (Object) Double.parseDouble(text);
            default -> text;
          });
        }
        features.add(MVTFeature.builder().index(features.size()).id(id).geometry(geometry).properties(properties).build());
      }
      layers.add(new Layer(name, features, 4096));
    }
    return new MapboxVectorTile(layers);
  }

  static void decode(Path path) throws Exception {
    try (var in = new java.io.DataInputStream(new java.io.BufferedInputStream(new java.io.FileInputStream(path.toFile())))) {
      while (in.available() > 0) {
        int z = in.readInt(), x = in.readInt(), y = in.readInt(), len = in.readInt();
        byte[] bytes = in.readNBytes(len);
        var tile = MltDecoder.decodeMlTile(bytes);
        for (var layer : tile.getLayerStream().toList()) {
          for (var f : layer.features()) {
            var props = new java.util.TreeMap<String, Object>();
            f.getProperties().forEach(p -> {
              var v = p.getValue(f.getIndex());
              if (v != null) {
                props.put(p.getName(), v);
              }
            });
            StringBuilder sb = new StringBuilder();
            props.forEach((k, v) -> sb.append(k).append('=').append(v).append('(').append(v.getClass().getSimpleName())
              .append(") "));
            System.out.println(z + "/" + x + "/" + y + "\t" + layer.name() + "\t" + (f.idOrNull() != null ? f.getId() : "-") + "\t" +
              f.getGeometry().toText() + "\t" + sb.toString().trim());
          }
        }
      }
    }
  }

  static byte[] encode(MapboxVectorTile mltInput, boolean includeIds, boolean fsst, boolean fastpfor, boolean tessellate,
    boolean outline, boolean reorder, boolean sharedDict) throws Exception {
    Set<String> stringColumns = new HashSet<>();
    Map<String, Set<String>> stringColumnsByLayer = new HashMap<>();
    if (sharedDict) {
      findStringColumns(mltInput, stringColumns, stringColumnsByLayer);
    }
    ColumnMappingConfig columnMappings = stringColumns.isEmpty() ? EMPTY_COLUMN_MAPPING :
      ColumnMappingConfig.of(MATCH_ALL, List.of(new ColumnMapping(stringColumns, true)));
    var conversionConfig = ConversionConfig.builder()
      .includeIds(includeIds)
      .useFastPFOR(fastpfor)
      .useFSST(fsst)
      .typeMismatchPolicy(ConversionConfig.TypeMismatchPolicy.COERCE)
      .optimizations(mltInput.getLayerStream().collect(Collectors.toMap(
        Layer::name,
        layer -> {
          Set<String> layerStringColumns = stringColumnsByLayer.get(layer.name());
          return new FeatureTableOptimizations(reorder, !includeIds,
            layerStringColumns == null || layerStringColumns.isEmpty() ? null :
              List.of(new ColumnMapping(layerStringColumns, true)));
        }
      )))
      .preTessellatePolygons(tessellate)
      .outlineFeatureTableNames(outline ? List.of("ALL") : List.of())
      .useMortonEncoding(true)
      .build();
    var tilesetMetadata = MltConverter.createTilesetMetadata(mltInput, conversionConfig, columnMappings, includeIds);
    return MltConverter.encode(mltInput, tilesetMetadata, conversionConfig, null);
  }

  private static void findStringColumns(MapboxVectorTile mltInput, Set<String> stringColumns,
    Map<String, Set<String>> stringColumnsByLayer) {
    Map<String, Integer> valueCounts = new HashMap<>();
    Set<String> notStringColumns = new HashSet<>();
    int numRepeats = 0;
    boolean haveEnoughRepeatedValues = false;
    for (var layer : mltInput.getLayers()) {
      for (var feature : layer.features()) {
        for (var property : feature.getProperties()) {
          if (property.getValue(feature.getIndex()) instanceof String value) {
            if (!haveEnoughRepeatedValues) {
              int count = valueCounts.merge(value, 1, Integer::sum);
              if (count > 1) {
                numRepeats += count == 2 ? 2 : 1;
                if (numRepeats >= 50) {
                  haveEnoughRepeatedValues = true;
                }
              }
            }
            stringColumns.add(property.getName());
            stringColumnsByLayer.computeIfAbsent(layer.name(), name -> new HashSet<>()).add(property.getName());
          } else {
            notStringColumns.add(property.getName());
          }
        }
      }
    }
    if (!haveEnoughRepeatedValues) {
      stringColumns.clear();
      stringColumnsByLayer.clear();
    } else {
      stringColumns.removeAll(notStringColumns);
      stringColumnsByLayer.values().forEach(c -> c.removeAll(notStringColumns));
    }
  }
}
